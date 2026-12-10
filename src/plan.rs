//! Pure reconciliation logic: compare declared config against the live state
//! and produce a plan that both `--dry-run` and the real run consume.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::config::{
    ActionsConfig, AllowedActions, BypassActor, BypassMode, Config, Enforcement, FeaturesConfig,
    MergeCommitMessage, MergeCommitTitle, MergeConfig, PullRequestConfig,
    PullRequestCreationPolicy, RefNameCondition, RepoConfig, Rule, RulesetConditions,
    RulesetConfig, RulesetTarget, SelectedActionsConfig, SquashCommitMessage, SquashCommitTitle,
    SquashConfig, Toggle, Visibility, WorkflowPermission,
};
use crate::github::{
    ActionsPermissions, CreateRepo, HttpApi, Repo, Ruleset, RulesetSummary, SelectedActions,
    WorkflowPermissions,
};

/// A single user-visible difference.
#[derive(Debug, Clone)]
pub struct Change {
    pub scope: String,
    pub field: String,
    /// `None` means the value is not currently set / the repo does not exist.
    pub from: Option<String>,
    pub to: String,
}

impl Change {
    fn new(scope: &str, field: &str, from: Option<String>, to: impl Into<String>) -> Self {
        Self {
            scope: scope.to_string(),
            field: field.to_string(),
            from,
            to: to.into(),
        }
    }
}

/// An informational difference that `nixit` deliberately leaves unchanged.
#[derive(Debug, Clone)]
pub struct Notice {
    pub scope: String,
    pub field: String,
    /// Human-readable description of the live state.
    pub message: String,
}

impl Notice {
    fn new(scope: &str, field: &str, message: impl Into<String>) -> Self {
        Self {
            scope: scope.to_string(),
            field: field.to_string(),
            message: message.into(),
        }
    }
}

/// Describe a live value that is not managed by the configuration.
fn unmanaged(value: impl std::fmt::Display) -> String {
    format!("{value} (live, not managed; left unchanged)")
}

#[derive(Debug, Clone, Default)]
pub struct ActionsPlan {
    pub permissions: Option<ActionsPermissions>,
    pub workflow: Option<WorkflowPermissions>,
    pub selected: Option<SelectedActions>,
    pub changes: Vec<Change>,
}

/// A planned change to one repository ruleset.
#[derive(Debug, Clone)]
pub struct RulesetPlan {
    pub name: String,
    /// `None` means the ruleset does not exist yet and must be created.
    pub id: Option<u64>,
    /// Full body for `POST /rulesets` or `PUT /rulesets/{id}`.
    pub body: Value,
    pub changes: Vec<Change>,
}

/// A ruleset that the default reconciliation mode will remove.
#[derive(Debug, Clone)]
pub struct RulesetDeletion {
    pub name: String,
    pub id: u64,
}

/// Everything to reconcile for one repository.
#[derive(Debug, Clone)]
pub struct RepoPlan {
    /// Configuration attribute key (the resolved repository name may differ).
    pub key: String,
    pub owner: String,
    pub repo: String,
    pub exists: bool,
    pub create_spec: Option<CreateRepo>,
    pub settings: Option<Map<String, Value>>,
    pub topics: Option<Vec<String>>,
    pub actions: Option<ActionsPlan>,
    pub rulesets: Vec<RulesetPlan>,
    /// Rulesets that are not declared and must be deleted in the default mode.
    pub ruleset_deletions: Vec<RulesetDeletion>,
    pub changes: Vec<Change>,
    /// Differences in live state that the configuration does not manage.
    pub notices: Vec<Notice>,
}

impl RepoPlan {
    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }

    pub fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }
}

/// Build a plan for every repository in the configuration.
///
/// A repository's owner comes from its own `owner` field, falling back to the
/// authenticated user. With `authoritative`, the configuration is treated as the
/// complete desired state instead of a set of overrides.
pub fn build_plan(
    api: &HttpApi,
    config: &Config,
    verbose: bool,
    authoritative: bool,
) -> Result<Vec<RepoPlan>> {
    // The authenticated user is only needed for repositories without an owner.
    let login = if config.repos.values().any(|cfg| cfg.owner.is_none()) {
        Some(api.login()?)
    } else {
        None
    };

    let mut plans = Vec::new();
    for (key, cfg) in &config.repos {
        let owner = cfg
            .owner
            .clone()
            .or_else(|| login.clone())
            .with_context(|| format!("no owner for repository `{key}`"))?;
        plans.push(plan_repo(api, &owner, key, cfg, verbose, authoritative)?);
    }
    Ok(plans)
}

/// Build a plan for a single repository.
///
/// `key` is the configuration attribute key; the GitHub repository name is
/// `cfg.name` when set, otherwise `key`. With `authoritative`, absent settings
/// resolve to GitHub's defaults and undeclared live state is scheduled for
/// removal.
pub fn plan_repo(
    api: &HttpApi,
    owner: &str,
    key: &str,
    cfg: &RepoConfig,
    verbose: bool,
    authoritative: bool,
) -> Result<RepoPlan> {
    let name = repo_name(key, cfg);
    // Never infer visibility: flipping a private repository to GitHub's public
    // default is the one destructive default that is easy to miss.
    if authoritative && cfg.visibility.is_none() {
        bail!(
            "repository `{key}`: `visibility` must be declared in the default reconciliation \
             mode; add it or pass `--declared-only`"
        );
    }
    let current = api.get_repo(owner, name)?;
    let exists = current.is_some();
    let repo = current.unwrap_or_default();

    // The default mode completes the configuration with defaults, so the
    // same reconciliation code can enforce every setting.
    let completed;
    let cfg = if authoritative {
        completed = complete_repo_config(cfg);
        &completed
    } else {
        cfg
    };

    // Actions state is needed when the configuration declares actions settings
    // and, in verbose mode, to report live values. The default mode always
    // completes actions settings, so it always reads them.
    // GitHub answers `409 Conflict` for `selected-actions` when the repository
    // policy is not `selected`, so only ask for it when relevant.
    let (perms, wf, sel) = if exists && (cfg.actions.is_some() || verbose) {
        let perms = api
            .get_actions_permissions(owner, name)?
            .unwrap_or_default();
        let wf = api
            .get_workflow_permissions(owner, name)?
            .unwrap_or_default();
        let wants_selected = perms.allowed_actions == AllowedActions::Selected
            || cfg.actions.as_ref().and_then(|a| a.policy) == Some(AllowedActions::Selected);
        let sel = if wants_selected {
            api.get_selected_actions(owner, name)?.unwrap_or_default()
        } else {
            SelectedActions::default()
        };
        (perms, wf, sel)
    } else {
        (
            ActionsPermissions::default(),
            WorkflowPermissions::default(),
            SelectedActions::default(),
        )
    };

    let (settings, mut changes) = settings_patch(cfg, &repo);
    let topics = match topics_change(cfg, &repo.topics) {
        Some(change) => {
            changes.push(change);
            cfg.topics.clone()
        }
        None => None,
    };

    let mut notices = Vec::new();
    if verbose && exists && !authoritative {
        notices.extend(settings_notices(cfg, &repo));
        if let Some(notice) = topics_notice(cfg, &repo.topics) {
            notices.push(notice);
        }
        notices.extend(actions_notices(cfg.actions.as_ref(), perms, wf, &sel));
    }

    let actions = cfg
        .actions
        .as_ref()
        .and_then(|a| plan_actions(a, perms, wf, sel));
    if let Some(a) = &actions {
        changes.extend(a.changes.iter().cloned());
    }

    let (rule_plans, ruleset_deletions, ruleset_notices) =
        plan_rulesets(api, owner, name, exists, cfg, verbose, authoritative)?;
    for ruleset in &rule_plans {
        changes.extend(ruleset.changes.iter().cloned());
    }
    for deletion in &ruleset_deletions {
        changes.push(Change::new(
            "rulesets",
            &deletion.name,
            Some("present".to_string()),
            "delete",
        ));
    }
    notices.extend(ruleset_notices);

    let create_spec = (!exists).then(|| build_create_spec(name, cfg));
    if !exists {
        changes.insert(0, Change::new("repository", "create", None, "create"));
    }

    Ok(RepoPlan {
        key: key.to_string(),
        owner: owner.to_string(),
        repo: name.to_string(),
        exists,
        create_spec,
        settings: (!settings.is_empty()).then_some(settings),
        topics,
        actions,
        rulesets: rule_plans,
        ruleset_deletions,
        changes,
        notices,
    })
}

/// Fill in GitHub's defaults for every setting the configuration leaves out.
///
/// The default mode feeds the result through the normal reconciler, so absent
/// options are enforced with GitHub's defaults instead of being treated as
/// "leave it alone".
fn complete_repo_config(cfg: &RepoConfig) -> RepoConfig {
    let visibility = cfg.visibility.unwrap_or(Visibility::Public);
    RepoConfig {
        name: cfg.name.clone(),
        owner: cfg.owner.clone(),
        description: Some(cfg.description.clone().unwrap_or_default()),
        homepage: Some(cfg.homepage.clone().unwrap_or_default()),
        topics: Some(cfg.topics.clone().unwrap_or_default()),
        visibility: Some(visibility),
        features: Some(complete_features(cfg.features.as_ref())),
        is_template: Some(cfg.is_template.unwrap_or(false)),
        is_archived: Some(cfg.is_archived.unwrap_or(false)),
        // GitHub ignores `allow_forking` on private repositories.
        allow_forking: (visibility != Visibility::Private)
            .then(|| cfg.allow_forking.unwrap_or(true)),
        pull: Some(complete_pull(cfg.pull.as_ref())),
        actions: Some(complete_actions(cfg.actions.as_ref())),
        rulesets: Some(
            cfg.rulesets
                .as_ref()
                .map(|rulesets| {
                    rulesets
                        .iter()
                        .map(|(key, ruleset)| (key.clone(), complete_ruleset(ruleset)))
                        .collect()
                })
                .unwrap_or_default(),
        ),
    }
}

fn complete_features(features: Option<&FeaturesConfig>) -> FeaturesConfig {
    let toggle = |feature: Option<&Toggle>, default: bool| Toggle {
        enable: Some(feature.and_then(|toggle| toggle.enable).unwrap_or(default)),
    };
    FeaturesConfig {
        wiki: Some(toggle(features.and_then(|f| f.wiki.as_ref()), true)),
        issues: Some(toggle(features.and_then(|f| f.issues.as_ref()), true)),
        projects: Some(toggle(features.and_then(|f| f.projects.as_ref()), true)),
        discussions: Some(toggle(features.and_then(|f| f.discussions.as_ref()), false)),
    }
}

fn complete_pull(pull: Option<&PullRequestConfig>) -> PullRequestConfig {
    let merge = pull.and_then(|pull| pull.merge.as_ref());
    let squash = pull.and_then(|pull| pull.squash.as_ref());
    PullRequestConfig {
        enable: Some(pull.and_then(|pull| pull.enable).unwrap_or(true)),
        creation_policy: Some(
            pull.and_then(|pull| pull.creation_policy)
                .unwrap_or(PullRequestCreationPolicy::All),
        ),
        merge: Some(MergeConfig {
            enable: Some(merge.and_then(|merge| merge.enable).unwrap_or(true)),
            commit_title: Some(
                merge
                    .and_then(|merge| merge.commit_title)
                    .unwrap_or(MergeCommitTitle::MergeMessage),
            ),
            commit_message: Some(
                merge
                    .and_then(|merge| merge.commit_message)
                    .unwrap_or(MergeCommitMessage::PrTitle),
            ),
        }),
        squash: Some(SquashConfig {
            enable: Some(squash.and_then(|squash| squash.enable).unwrap_or(true)),
            commit_title: Some(
                squash
                    .and_then(|squash| squash.commit_title)
                    .unwrap_or(SquashCommitTitle::CommitOrPrTitle),
            ),
            commit_message: Some(
                squash
                    .and_then(|squash| squash.commit_message)
                    .unwrap_or(SquashCommitMessage::CommitMessages),
            ),
        }),
        rebase: Some(Toggle {
            enable: Some(
                pull.and_then(|pull| pull.rebase.as_ref())
                    .and_then(|rebase| rebase.enable)
                    .unwrap_or(true),
            ),
        }),
        auto_merge: Some(pull.and_then(|pull| pull.auto_merge).unwrap_or(false)),
        delete_branch_on_merge: Some(
            pull.and_then(|pull| pull.delete_branch_on_merge)
                .unwrap_or(false),
        ),
        update_branch: Some(pull.and_then(|pull| pull.update_branch).unwrap_or(false)),
        web_commit_signoff_required: Some(
            pull.and_then(|pull| pull.web_commit_signoff_required)
                .unwrap_or(false),
        ),
    }
}

fn complete_actions(actions: Option<&ActionsConfig>) -> ActionsConfig {
    let policy = actions
        .and_then(|actions| actions.policy)
        .unwrap_or(AllowedActions::All);
    let selected = actions.and_then(|actions| actions.selected.as_ref());
    let selected = (policy == AllowedActions::Selected).then(|| SelectedActionsConfig {
        github_owned: Some(
            selected
                .and_then(|selected| selected.github_owned)
                .unwrap_or(true),
        ),
        verified: Some(
            selected
                .and_then(|selected| selected.verified)
                .unwrap_or(false),
        ),
        patterns: Some(
            selected
                .and_then(|selected| selected.patterns.clone())
                .unwrap_or_default(),
        ),
    });
    ActionsConfig {
        enable: Some(actions.and_then(|actions| actions.enable).unwrap_or(true)),
        policy: Some(policy),
        selected,
        default_token_permissions: Some(
            actions
                .and_then(|actions| actions.default_token_permissions)
                .unwrap_or(WorkflowPermission::Read),
        ),
        allow_pr_approval: Some(
            actions
                .and_then(|actions| actions.allow_pr_approval)
                .unwrap_or(false),
        ),
    }
}

fn complete_ruleset(ruleset: &RulesetConfig) -> RulesetConfig {
    let target = ruleset.target.unwrap_or(RulesetTarget::Branch);
    let conditions = if target == RulesetTarget::Push {
        ruleset.conditions.clone()
    } else {
        // Match GitHub's ruleset UI: branch rulesets default to the default
        // branch, tag rulesets to every tag.
        let default_include = match target {
            RulesetTarget::Branch => "~DEFAULT_BRANCH",
            RulesetTarget::Tag => "~ALL",
            RulesetTarget::Push => unreachable!("push rulesets have no ref_name conditions"),
        };
        let ref_name = ruleset
            .conditions
            .as_ref()
            .and_then(|conditions| conditions.ref_name.as_ref());
        Some(RulesetConditions {
            ref_name: Some(RefNameCondition {
                include: Some(
                    ref_name
                        .and_then(|ref_name| ref_name.include.clone())
                        .unwrap_or_else(|| vec![default_include.to_string()]),
                ),
                exclude: Some(
                    ref_name
                        .and_then(|ref_name| ref_name.exclude.clone())
                        .unwrap_or_default(),
                ),
            }),
        })
    };
    RulesetConfig {
        name: ruleset.name.clone(),
        target: Some(target),
        enforcement: Some(ruleset.enforcement.unwrap_or(Enforcement::Active)),
        conditions,
        bypass_actors: Some(ruleset.bypass_actors.clone().unwrap_or_default()),
        rules: Some(ruleset.rules.clone().unwrap_or_default()),
    }
}

/// Compute the `PATCH /repos` fields that differ from the live state.
fn settings_patch(cfg: &RepoConfig, repo: &Repo) -> (Map<String, Value>, Vec<Change>) {
    let mut patch = Map::new();
    let mut changes = Vec::new();

    if let Some(vis) = cfg.visibility {
        let desired = vis == Visibility::Private;
        if desired != repo.private {
            patch.insert("private".to_string(), Value::Bool(desired));
            changes.push(Change::new(
                "",
                "visibility",
                Some(if repo.private { "private" } else { "public" }.to_string()),
                visibility_str(vis),
            ));
        }
    }

    push_string(
        &mut patch,
        &mut changes,
        "",
        "description",
        &cfg.description,
        &repo.description,
    );
    push_string(
        &mut patch,
        &mut changes,
        "",
        "homepage",
        &cfg.homepage,
        &repo.homepage,
    );

    if let Some(features) = &cfg.features {
        push_toggle(
            &mut patch,
            &mut changes,
            "features.wiki",
            features.wiki.as_ref().and_then(|t| t.enable),
            "has_wiki",
            repo.has_wiki.unwrap_or(true),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "features.issues",
            features.issues.as_ref().and_then(|t| t.enable),
            "has_issues",
            repo.has_issues.unwrap_or(true),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "features.projects",
            features.projects.as_ref().and_then(|t| t.enable),
            "has_projects",
            repo.has_projects.unwrap_or(true),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "features.discussions",
            features.discussions.as_ref().and_then(|t| t.enable),
            "has_discussions",
            repo.has_discussions.unwrap_or(false),
        );
    }

    push_bool(
        &mut patch,
        &mut changes,
        "",
        "is_template",
        "is_template",
        cfg.is_template,
        repo.is_template.unwrap_or(false),
    );
    push_bool(
        &mut patch,
        &mut changes,
        "",
        "is_archived",
        "archived",
        cfg.is_archived,
        repo.archived.unwrap_or(false),
    );
    push_bool(
        &mut patch,
        &mut changes,
        "",
        "allow_forking",
        "allow_forking",
        cfg.allow_forking,
        repo.allow_forking.unwrap_or(true),
    );

    if let Some(pull) = &cfg.pull {
        push_bool(
            &mut patch,
            &mut changes,
            "pull",
            "enable",
            "has_pull_requests",
            pull.enable,
            repo.has_pull_requests.unwrap_or(true),
        );
        push_choice(
            &mut patch,
            &mut changes,
            "pull",
            "creation_policy",
            "pull_request_creation_policy",
            pull.creation_policy.map(|policy| policy.api_str()),
            repo.pull_request_creation_policy.as_deref(),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "pull.merge",
            pull.merge.as_ref().and_then(|m| m.enable),
            "allow_merge_commit",
            repo.allow_merge_commit.unwrap_or(true),
        );
        push_choice(
            &mut patch,
            &mut changes,
            "pull.merge",
            "commit_title",
            "merge_commit_title",
            pull.merge
                .as_ref()
                .and_then(|m| m.commit_title)
                .map(|t| t.api_str()),
            repo.merge_commit_title.as_deref(),
        );
        push_choice(
            &mut patch,
            &mut changes,
            "pull.merge",
            "commit_message",
            "merge_commit_message",
            pull.merge
                .as_ref()
                .and_then(|m| m.commit_message)
                .map(|m| m.api_str()),
            repo.merge_commit_message.as_deref(),
        );
        pair_title_with_message(
            &mut patch,
            "merge_commit_message",
            "merge_commit_title",
            repo.merge_commit_title.as_deref(),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "pull.squash",
            pull.squash.as_ref().and_then(|m| m.enable),
            "allow_squash_merge",
            repo.allow_squash_merge.unwrap_or(true),
        );
        push_choice(
            &mut patch,
            &mut changes,
            "pull.squash",
            "commit_title",
            "squash_merge_commit_title",
            pull.squash
                .as_ref()
                .and_then(|m| m.commit_title)
                .map(|t| t.api_str()),
            repo.squash_merge_commit_title.as_deref(),
        );
        push_choice(
            &mut patch,
            &mut changes,
            "pull.squash",
            "commit_message",
            "squash_merge_commit_message",
            pull.squash
                .as_ref()
                .and_then(|m| m.commit_message)
                .map(|m| m.api_str()),
            repo.squash_merge_commit_message.as_deref(),
        );
        pair_title_with_message(
            &mut patch,
            "squash_merge_commit_message",
            "squash_merge_commit_title",
            repo.squash_merge_commit_title.as_deref(),
        );
        push_toggle(
            &mut patch,
            &mut changes,
            "pull.rebase",
            pull.rebase.as_ref().and_then(|t| t.enable),
            "allow_rebase_merge",
            repo.allow_rebase_merge.unwrap_or(true),
        );
        push_bool(
            &mut patch,
            &mut changes,
            "pull",
            "auto_merge",
            "allow_auto_merge",
            pull.auto_merge,
            repo.allow_auto_merge.unwrap_or(false),
        );
        push_bool(
            &mut patch,
            &mut changes,
            "pull",
            "delete_branch_on_merge",
            "delete_branch_on_merge",
            pull.delete_branch_on_merge,
            repo.delete_branch_on_merge.unwrap_or(false),
        );
        push_bool(
            &mut patch,
            &mut changes,
            "pull",
            "update_branch",
            "allow_update_branch",
            pull.update_branch,
            repo.allow_update_branch.unwrap_or(false),
        );
        push_bool(
            &mut patch,
            &mut changes,
            "pull",
            "web_commit_signoff_required",
            "web_commit_signoff_required",
            pull.web_commit_signoff_required,
            repo.web_commit_signoff_required.unwrap_or(false),
        );
    }

    (patch, changes)
}

/// Report every live setting the configuration does not declare. These values
/// are left untouched; they are surfaced only so the unmanaged state is visible.
fn settings_notices(cfg: &RepoConfig, repo: &Repo) -> Vec<Notice> {
    let mut notices = Vec::new();

    push_live_notice(
        &mut notices,
        "",
        "visibility",
        cfg.visibility.is_some(),
        Some(if repo.private { "private" } else { "public" }),
    );
    push_live_notice(
        &mut notices,
        "",
        "description",
        cfg.description.is_some(),
        repo.description
            .as_deref()
            .filter(|description| !description.is_empty()),
    );
    push_live_notice(
        &mut notices,
        "",
        "homepage",
        cfg.homepage.is_some(),
        repo.homepage
            .as_deref()
            .filter(|homepage| !homepage.is_empty()),
    );

    let features = cfg.features.as_ref();
    for (name, feature, live) in [
        (
            "wiki",
            features.and_then(|f| f.wiki.as_ref()),
            repo.has_wiki,
        ),
        (
            "issues",
            features.and_then(|f| f.issues.as_ref()),
            repo.has_issues,
        ),
        (
            "projects",
            features.and_then(|f| f.projects.as_ref()),
            repo.has_projects,
        ),
        (
            "discussions",
            features.and_then(|f| f.discussions.as_ref()),
            repo.has_discussions,
        ),
    ] {
        let declared = feature.and_then(|toggle| toggle.enable);
        push_live_notice(
            &mut notices,
            &format!("features.{name}"),
            "enable",
            declared.is_some(),
            live,
        );
    }

    push_live_notice(
        &mut notices,
        "",
        "is_template",
        cfg.is_template.is_some(),
        repo.is_template,
    );
    push_live_notice(
        &mut notices,
        "",
        "is_archived",
        cfg.is_archived.is_some(),
        repo.archived,
    );
    push_live_notice(
        &mut notices,
        "",
        "allow_forking",
        cfg.allow_forking.is_some(),
        repo.allow_forking,
    );

    let pull = cfg.pull.as_ref();
    push_live_notice(
        &mut notices,
        "pull",
        "enable",
        pull.and_then(|pull| pull.enable).is_some(),
        repo.has_pull_requests,
    );
    push_live_notice(
        &mut notices,
        "pull",
        "creation_policy",
        pull.and_then(|pull| pull.creation_policy).is_some(),
        repo.pull_request_creation_policy.as_deref(),
    );
    let merge = pull.and_then(|pull| pull.merge.as_ref());
    push_live_notice(
        &mut notices,
        "pull.merge",
        "enable",
        merge.and_then(|merge| merge.enable).is_some(),
        repo.allow_merge_commit,
    );
    push_live_notice(
        &mut notices,
        "pull.merge",
        "commit_title",
        merge.and_then(|merge| merge.commit_title).is_some(),
        repo.merge_commit_title.as_deref(),
    );
    push_live_notice(
        &mut notices,
        "pull.merge",
        "commit_message",
        merge.and_then(|merge| merge.commit_message).is_some(),
        repo.merge_commit_message.as_deref(),
    );
    let squash = pull.and_then(|pull| pull.squash.as_ref());
    push_live_notice(
        &mut notices,
        "pull.squash",
        "enable",
        squash.and_then(|squash| squash.enable).is_some(),
        repo.allow_squash_merge,
    );
    push_live_notice(
        &mut notices,
        "pull.squash",
        "commit_title",
        squash.and_then(|squash| squash.commit_title).is_some(),
        repo.squash_merge_commit_title.as_deref(),
    );
    push_live_notice(
        &mut notices,
        "pull.squash",
        "commit_message",
        squash.and_then(|squash| squash.commit_message).is_some(),
        repo.squash_merge_commit_message.as_deref(),
    );
    push_live_notice(
        &mut notices,
        "pull.rebase",
        "enable",
        pull.and_then(|pull| pull.rebase.as_ref())
            .and_then(|toggle| toggle.enable)
            .is_some(),
        repo.allow_rebase_merge,
    );
    push_live_notice(
        &mut notices,
        "pull",
        "auto_merge",
        pull.and_then(|pull| pull.auto_merge).is_some(),
        repo.allow_auto_merge,
    );
    push_live_notice(
        &mut notices,
        "pull",
        "delete_branch_on_merge",
        pull.and_then(|pull| pull.delete_branch_on_merge).is_some(),
        repo.delete_branch_on_merge,
    );
    push_live_notice(
        &mut notices,
        "pull",
        "update_branch",
        pull.and_then(|pull| pull.update_branch).is_some(),
        repo.allow_update_branch,
    );
    push_live_notice(
        &mut notices,
        "pull",
        "web_commit_signoff_required",
        pull.and_then(|pull| pull.web_commit_signoff_required)
            .is_some(),
        repo.web_commit_signoff_required,
    );

    notices
}

fn push_live_notice<T: std::fmt::Display>(
    notices: &mut Vec<Notice>,
    scope: &str,
    field: &str,
    declared: bool,
    live: Option<T>,
) {
    if !declared && let Some(value) = live {
        notices.push(Notice::new(scope, field, unmanaged(value)));
    }
}

fn push_toggle(
    patch: &mut Map<String, Value>,
    changes: &mut Vec<Change>,
    scope: &str,
    declared: Option<bool>,
    api_field: &str,
    current: bool,
) {
    push_bool(
        patch, changes, scope, "enable", api_field, declared, current,
    );
}

fn topics_change(cfg: &RepoConfig, current: &[String]) -> Option<Change> {
    let declared = cfg.topics.as_ref()?;
    let a: BTreeSet<&String> = declared.iter().collect();
    let b: BTreeSet<&String> = current.iter().collect();
    if a == b {
        return None;
    }
    let from = (!current.is_empty()).then(|| current.join(", "));
    Some(Change::new("", "topics", from, declared.join(", ")))
}

/// Report live topics when the configuration does not manage topics at all.
fn topics_notice(cfg: &RepoConfig, current: &[String]) -> Option<Notice> {
    if cfg.topics.is_some() || current.is_empty() {
        return None;
    }
    Some(Notice::new(
        "",
        "topics",
        unmanaged(format!("[{}]", current.join(", "))),
    ))
}

/// Report live action allow-list patterns when they are not declared.
fn actions_notices(
    cfg: Option<&ActionsConfig>,
    perms: ActionsPermissions,
    wf: WorkflowPermissions,
    sel: &SelectedActions,
) -> Vec<Notice> {
    let mut notices = Vec::new();
    push_live_notice(
        &mut notices,
        "actions",
        "enable",
        cfg.and_then(|cfg| cfg.enable).is_some(),
        Some(perms.enabled),
    );
    push_live_notice(
        &mut notices,
        "actions",
        "policy",
        cfg.and_then(|cfg| cfg.policy).is_some(),
        Some(allowed_actions_str(perms.allowed_actions)),
    );
    push_live_notice(
        &mut notices,
        "actions",
        "default_token_permissions",
        cfg.and_then(|cfg| cfg.default_token_permissions).is_some(),
        Some(workflow_permission_str(wf.default_workflow_permissions)),
    );
    push_live_notice(
        &mut notices,
        "actions",
        "allow_pr_approval",
        cfg.and_then(|cfg| cfg.allow_pr_approval).is_some(),
        Some(wf.can_approve_pull_request_reviews),
    );

    let desired_policy = cfg
        .and_then(|cfg| cfg.policy)
        .unwrap_or(perms.allowed_actions);
    if desired_policy == AllowedActions::Selected {
        let selected = cfg.and_then(|cfg| cfg.selected.as_ref());
        push_live_notice(
            &mut notices,
            "actions.selected",
            "github_owned",
            selected
                .and_then(|selected| selected.github_owned)
                .is_some(),
            Some(sel.github_owned_allowed),
        );
        push_live_notice(
            &mut notices,
            "actions.selected",
            "verified",
            selected.and_then(|selected| selected.verified).is_some(),
            Some(sel.verified_allowed),
        );
        if selected
            .and_then(|selected| selected.patterns.as_ref())
            .is_none()
            && !sel.patterns_allowed.is_empty()
        {
            notices.push(Notice::new(
                "actions.selected",
                "patterns",
                unmanaged(format!("[{}]", sel.patterns_allowed.join(", "))),
            ));
        }
    }
    notices
}

fn plan_actions(
    cfg: &ActionsConfig,
    perms: ActionsPermissions,
    wf: WorkflowPermissions,
    sel: SelectedActions,
) -> Option<ActionsPlan> {
    let scope = "actions";
    let mut changes = Vec::new();

    let desired_perms = ActionsPermissions {
        enabled: cfg.enable.unwrap_or(perms.enabled),
        allowed_actions: cfg.policy.unwrap_or(perms.allowed_actions),
    };
    if desired_perms.enabled != perms.enabled {
        changes.push(Change::new(
            scope,
            "enable",
            Some(perms.enabled.to_string()),
            desired_perms.enabled.to_string(),
        ));
    }
    if desired_perms.allowed_actions != perms.allowed_actions {
        changes.push(Change::new(
            scope,
            "policy",
            Some(allowed_actions_str(perms.allowed_actions)),
            allowed_actions_str(desired_perms.allowed_actions),
        ));
    }

    let desired_wf = WorkflowPermissions {
        default_workflow_permissions: cfg
            .default_token_permissions
            .unwrap_or(wf.default_workflow_permissions),
        can_approve_pull_request_reviews: cfg
            .allow_pr_approval
            .unwrap_or(wf.can_approve_pull_request_reviews),
    };
    if desired_wf.default_workflow_permissions != wf.default_workflow_permissions {
        changes.push(Change::new(
            scope,
            "default_token_permissions",
            Some(workflow_permission_str(wf.default_workflow_permissions)),
            workflow_permission_str(desired_wf.default_workflow_permissions),
        ));
    }
    if desired_wf.can_approve_pull_request_reviews != wf.can_approve_pull_request_reviews {
        changes.push(Change::new(
            scope,
            "allow_pr_approval",
            Some(wf.can_approve_pull_request_reviews.to_string()),
            desired_wf.can_approve_pull_request_reviews.to_string(),
        ));
    }

    // Allow-lists only matter once the policy is (or becomes) `selected`.
    let selected = cfg.selected.as_ref().and_then(|scfg| {
        if desired_perms.allowed_actions != AllowedActions::Selected {
            return None;
        }
        let desired = SelectedActions {
            github_owned_allowed: scfg.github_owned.unwrap_or(sel.github_owned_allowed),
            verified_allowed: scfg.verified.unwrap_or(sel.verified_allowed),
            patterns_allowed: scfg
                .patterns
                .clone()
                .unwrap_or_else(|| sel.patterns_allowed.clone()),
        };
        if desired == sel {
            return None;
        }
        changes.push(Change::new(
            scope,
            "selected",
            Some(format!(
                "github_owned={}, verified={}, patterns=[{}]",
                sel.github_owned_allowed,
                sel.verified_allowed,
                sel.patterns_allowed.join(", ")
            )),
            format!(
                "github_owned={}, verified={}, patterns=[{}]",
                desired.github_owned_allowed,
                desired.verified_allowed,
                desired.patterns_allowed.join(", ")
            ),
        ));
        Some(desired)
    });

    if changes.is_empty() {
        return None;
    }
    Some(ActionsPlan {
        permissions: (desired_perms != perms).then_some(desired_perms),
        workflow: (desired_wf != wf).then_some(desired_wf),
        selected,
        changes,
    })
}

fn plan_rulesets(
    api: &HttpApi,
    owner: &str,
    repo: &str,
    exists: bool,
    cfg: &RepoConfig,
    verbose: bool,
    authoritative: bool,
) -> Result<(Vec<RulesetPlan>, Vec<RulesetDeletion>, Vec<Notice>)> {
    let declares_rulesets = cfg
        .rulesets
        .as_ref()
        .is_some_and(|rulesets| !rulesets.is_empty());
    // In the default mode an empty repository ruleset list means "delete
    // every live ruleset", so the list is needed even when nothing is declared.
    let existing = if exists && (declares_rulesets || verbose || authoritative) {
        if declares_rulesets {
            api.list_rulesets(owner, repo)?
        } else {
            api.list_rulesets_optional(owner, repo)?.unwrap_or_default()
        }
    } else {
        Vec::new()
    };

    let mut plans = Vec::new();
    let mut deletions = Vec::new();
    let mut notices = Vec::new();

    let Some(ruleset_cfgs) = &cfg.rulesets else {
        if verbose {
            for summary in &existing {
                notices.push(undeclared_ruleset_notice(summary));
            }
        }
        return Ok((plans, deletions, notices));
    };

    let declared_names: BTreeSet<&str> = ruleset_cfgs
        .iter()
        .map(|(key, ruleset)| ruleset.name.as_deref().unwrap_or(key))
        .collect();

    for (key, ruleset) in ruleset_cfgs {
        let name = ruleset.name.as_deref().unwrap_or(key);
        let current = existing
            .iter()
            .find(|summary| summary.name == name)
            .map(|summary| api.get_ruleset(owner, repo, summary.id))
            .transpose()?;
        if verbose
            && !authoritative
            && let Some(current) = current.as_ref()
        {
            notices.extend(ruleset_notices(key, ruleset, current));
        }
        if let Some(plan) = plan_ruleset(key, name, ruleset, current.as_ref()) {
            plans.push(plan);
        }
    }

    for summary in &existing {
        if declared_names.contains(summary.name.as_str()) {
            continue;
        }
        if authoritative {
            deletions.push(RulesetDeletion {
                name: summary.name.clone(),
                id: summary.id,
            });
        } else if verbose {
            notices.push(undeclared_ruleset_notice(summary));
        }
    }

    Ok((plans, deletions, notices))
}

fn undeclared_ruleset_notice(summary: &RulesetSummary) -> Notice {
    Notice::new(
        "rulesets",
        &summary.name,
        format!(
            "live ruleset id {} is not declared; left unchanged",
            summary.id
        ),
    )
}

/// Informational differences in a live ruleset that are intentionally not
/// reconciled, because the configuration does not declare the corresponding
/// field.
fn ruleset_notices(key: &str, cfg: &RulesetConfig, current: &Ruleset) -> Vec<Notice> {
    let scope = format!("rulesets.{key}");
    let mut notices = Vec::new();

    if cfg.target.is_none()
        && let Some(target) = &current.target
    {
        notices.push(Notice::new(&scope, "target", unmanaged(target)));
    }
    if cfg.enforcement.is_none() {
        notices.push(Notice::new(
            &scope,
            "enforcement",
            unmanaged(&current.enforcement),
        ));
    }

    if cfg.bypass_actors.is_none()
        && let Some(actors) = &current.bypass_actors
        && !actors.is_empty()
    {
        notices.push(Notice::new(
            &scope,
            "bypass_actors",
            unmanaged(display_value(&canonicalize(&Value::Array(actors.clone())))),
        ));
    }

    if cfg.rules.is_none()
        && let Some(rules) = &current.rules
        && !rules.is_empty()
    {
        notices.push(Notice::new(
            &scope,
            "rules",
            unmanaged(display_value(&canonicalize(&Value::Array(rules.clone())))),
        ));
    }

    notices.extend(ref_name_notices(&scope, cfg, current));
    notices
}

/// Report live `ref_name` include/exclude lists that the configuration leaves
/// alone. Declared sides replace the live list, undeclared sides are carried
/// over from GitHub and are surfaced here.
fn ref_name_notices(scope: &str, cfg: &RulesetConfig, current: &Ruleset) -> Vec<Notice> {
    let Some(current_ref) = current
        .conditions
        .as_ref()
        .and_then(|conditions| conditions.get("ref_name"))
    else {
        return Vec::new();
    };

    let declared_ref = cfg
        .conditions
        .as_ref()
        .and_then(|conditions| conditions.ref_name.as_ref());

    let Some(declared_ref) = declared_ref else {
        return vec![Notice::new(
            scope,
            "conditions.ref_name",
            unmanaged(display_value(&canonicalize(current_ref))),
        )];
    };

    let mut notices = Vec::new();
    for (declared, live_key) in [
        (declared_ref.include.is_some(), "include"),
        (declared_ref.exclude.is_some(), "exclude"),
    ] {
        if declared {
            continue;
        }
        if let Some(items) = current_ref
            .get(live_key)
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            notices.push(Notice::new(
                scope,
                &format!("conditions.ref_name.{live_key}"),
                unmanaged(display_value(&canonicalize(&Value::Array(items.clone())))),
            ));
        }
    }
    notices
}

/// Plan a single ruleset, or `None` when it already matches.
fn plan_ruleset(
    key: &str,
    name: &str,
    cfg: &RulesetConfig,
    current: Option<&Ruleset>,
) -> Option<RulesetPlan> {
    let scope = format!("rulesets.{key}");
    let body = build_ruleset_body(name, cfg, current);

    let Some(current) = current else {
        return Some(RulesetPlan {
            name: name.to_string(),
            id: None,
            body,
            changes: vec![Change::new(&scope, "create", None, "create")],
        });
    };

    let desired = canonicalize(&ruleset_desired(cfg));
    let live = canonicalize(&ruleset_current(current));
    if covers(&desired, &live) {
        return None;
    }

    let mut changes = Vec::new();
    diff(&scope, "", &desired, &live, &mut changes);
    Some(RulesetPlan {
        name: name.to_string(),
        id: Some(current.id),
        body,
        changes,
    })
}

/// Build the full ruleset body sent on create or update. Undeclared fields are
/// carried over from the live ruleset so an update never drops them.
fn build_ruleset_body(name: &str, cfg: &RulesetConfig, current: Option<&Ruleset>) -> Value {
    let mut body = Map::new();
    body.insert("name".to_string(), Value::String(name.to_string()));

    let target = cfg
        .target
        .map(RulesetTarget::api_str)
        .map(|value| Value::String(value.to_string()))
        .or_else(|| current.and_then(|c| c.target.clone()).map(Value::String))
        .unwrap_or_else(|| Value::String("branch".to_string()));
    body.insert("target".to_string(), target);

    let enforcement = cfg
        .enforcement
        .map(Enforcement::api_str)
        .map(|value| Value::String(value.to_string()))
        .or_else(|| current.map(|c| Value::String(c.enforcement.clone())))
        .unwrap_or_else(|| Value::String("active".to_string()));
    body.insert("enforcement".to_string(), enforcement);

    let current_conditions = current.and_then(|c| c.conditions.as_ref());
    match &cfg.conditions {
        Some(_) => {
            if let Some(conditions) = merge_conditions(cfg.conditions.as_ref(), current_conditions)
                && conditions
                    .as_object()
                    .is_some_and(|object| !object.is_empty())
            {
                body.insert("conditions".to_string(), conditions);
            }
        }
        None => {
            if let Some(conditions) = current_conditions {
                body.insert("conditions".to_string(), conditions.clone());
            }
        }
    }

    if let Some(actors) = &cfg.bypass_actors {
        body.insert(
            "bypass_actors".to_string(),
            Value::Array(actors.iter().map(bypass_actor_value).collect()),
        );
    } else if let Some(actors) = current.and_then(|c| c.bypass_actors.as_ref()) {
        body.insert("bypass_actors".to_string(), Value::Array(actors.clone()));
    }

    if let Some(rules) = &cfg.rules {
        body.insert(
            "rules".to_string(),
            Value::Array(rules.iter().map(rule_value).collect()),
        );
    } else if let Some(rules) = current.and_then(|c| c.rules.as_ref()) {
        body.insert("rules".to_string(), Value::Array(rules.clone()));
    }

    Value::Object(body)
}

/// The declared fields of a ruleset, used for change detection.
fn ruleset_desired(cfg: &RulesetConfig) -> Value {
    let mut map = Map::new();
    if let Some(target) = cfg.target {
        map.insert(
            "target".to_string(),
            Value::String(target.api_str().to_string()),
        );
    }
    if let Some(enforcement) = cfg.enforcement {
        map.insert(
            "enforcement".to_string(),
            Value::String(enforcement.api_str().to_string()),
        );
    }
    if let Some(conditions) = &cfg.conditions {
        let mut conditions_value = Map::new();
        if let Some(ref_name) = &conditions.ref_name {
            let mut patterns = Map::new();
            if let Some(include) = &ref_name.include {
                patterns.insert("include".to_string(), json_string_list(include));
            }
            if let Some(exclude) = &ref_name.exclude {
                patterns.insert("exclude".to_string(), json_string_list(exclude));
            }
            conditions_value.insert("ref_name".to_string(), Value::Object(patterns));
        }
        map.insert("conditions".to_string(), Value::Object(conditions_value));
    }
    if let Some(actors) = &cfg.bypass_actors {
        map.insert(
            "bypass_actors".to_string(),
            Value::Array(actors.iter().map(bypass_actor_value).collect()),
        );
    }
    if let Some(rules) = &cfg.rules {
        map.insert(
            "rules".to_string(),
            Value::Array(rules.iter().map(rule_value).collect()),
        );
    }
    Value::Object(map)
}

/// The managed fields of a live ruleset, used for change detection.
fn ruleset_current(current: &Ruleset) -> Value {
    let mut map = Map::new();
    if let Some(target) = &current.target {
        map.insert("target".to_string(), Value::String(target.clone()));
    }
    map.insert(
        "enforcement".to_string(),
        Value::String(current.enforcement.clone()),
    );
    if let Some(conditions) = &current.conditions {
        map.insert("conditions".to_string(), conditions.clone());
    }
    if let Some(actors) = &current.bypass_actors {
        map.insert("bypass_actors".to_string(), Value::Array(actors.clone()));
    }
    if let Some(rules) = &current.rules {
        map.insert("rules".to_string(), Value::Array(rules.clone()));
    }
    Value::Object(map)
}

/// Merge declared conditions over the live ones, so an update keeps whichever
/// of `include`/`exclude` was not declared.
///
/// GitHub requires both `include` and `exclude` under `ref_name`, so whenever a
/// `ref_name` condition is emitted the missing side defaults to an empty list
/// instead of being omitted. This matters on create, where there is no live
/// ruleset to fall back to and an omitted `exclude` fails with
/// `422 Validation Failed: "Missing required parameter \`exclude\`"`.
fn merge_conditions(cfg: Option<&RulesetConditions>, current: Option<&Value>) -> Option<Value> {
    let cfg = cfg?;
    let current_ref = current.and_then(|value| value.get("ref_name"));
    let declared_ref = cfg.ref_name.as_ref();
    let mut ref_name = Map::new();

    if declared_ref.is_some() || current_ref.is_some() {
        let include = declared_ref
            .and_then(|r| r.include.clone())
            .or_else(|| {
                current_ref
                    .and_then(|r| r.get("include"))
                    .and_then(string_list)
            })
            .unwrap_or_default();
        ref_name.insert("include".to_string(), json_string_list(&include));

        let exclude = declared_ref
            .and_then(|r| r.exclude.clone())
            .or_else(|| {
                current_ref
                    .and_then(|r| r.get("exclude"))
                    .and_then(string_list)
            })
            .unwrap_or_default();
        ref_name.insert("exclude".to_string(), json_string_list(&exclude));
    }

    let mut conditions = Map::new();
    if !ref_name.is_empty() {
        conditions.insert("ref_name".to_string(), Value::Object(ref_name));
    }
    Some(Value::Object(conditions))
}

fn bypass_actor_value(actor: &BypassActor) -> Value {
    let mut map = Map::new();
    map.insert(
        "actor_type".to_string(),
        Value::String(actor.actor_type.api_str().to_string()),
    );
    if actor.actor_type.needs_actor_id()
        && let Some(actor_id) = actor.actor_id
    {
        map.insert("actor_id".to_string(), Value::from(actor_id));
    }
    map.insert(
        "bypass_mode".to_string(),
        Value::String(
            actor
                .bypass_mode
                .unwrap_or(BypassMode::Always)
                .api_str()
                .to_string(),
        ),
    );
    Value::Object(map)
}

fn rule_value(rule: &Rule) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), Value::String(rule.rule_type.clone()));
    if let Some(parameters) = &rule.parameters
        && !parameters.is_empty()
    {
        map.insert("parameters".to_string(), Value::Object(parameters.clone()));
    }
    Value::Object(map)
}

fn json_string_list(values: &[String]) -> Value {
    Value::Array(values.iter().map(|v| Value::String(v.clone())).collect())
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    })
}

/// Recursively sort arrays so that comparisons are order-insensitive.
fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut items: Vec<Value> = items.iter().map(canonicalize).collect();
            items.sort_by_key(sort_key);
            Value::Array(items)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), canonicalize(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn sort_key(value: &Value) -> String {
    if let Some(key) = value.get("type").and_then(Value::as_str) {
        return format!("0:{key}");
    }
    if let Some(key) = value.get("context").and_then(Value::as_str) {
        return format!("1:{key}");
    }
    if let Some(key) = value.get("actor_type").and_then(Value::as_str) {
        let id = value.get("actor_id").and_then(Value::as_u64).unwrap_or(0);
        return format!("2:{key}:{id}");
    }
    if let Some(key) = value.as_str() {
        return format!("3:{key}");
    }
    serde_json::to_string(value).unwrap_or_default()
}

/// Whether every declared value is present and equal in the live ruleset.
/// Extra fields returned by GitHub are ignored.
fn covers(desired: &Value, current: &Value) -> bool {
    match (desired, current) {
        (Value::Object(desired), Value::Object(current)) => desired
            .iter()
            .all(|(key, value)| current.get(key).is_some_and(|live| covers(value, live))),
        (Value::Array(desired), Value::Array(current)) => {
            desired.len() == current.len()
                && desired
                    .iter()
                    .zip(current)
                    .all(|(value, live)| covers(value, live))
        }
        _ => desired == current,
    }
}

fn diff(scope: &str, path: &str, desired: &Value, current: &Value, changes: &mut Vec<Change>) {
    if covers(desired, current) {
        return;
    }
    match (desired, current) {
        (Value::Object(desired), Value::Object(current)) => {
            for (key, value) in desired {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match current.get(key) {
                    Some(live) => diff(scope, &child, value, live, changes),
                    None => changes.push(Change::new(scope, &child, None, display_value(value))),
                }
            }
        }
        _ => changes.push(Change::new(
            scope,
            path,
            Some(display_value(current)),
            display_value(desired),
        )),
    }
}

fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_string(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// The GitHub repository name for a configuration entry: the explicit `name`,
/// or the configuration attribute key when it is absent.
fn repo_name<'a>(key: &'a str, cfg: &'a RepoConfig) -> &'a str {
    cfg.name.as_deref().unwrap_or(key)
}

fn build_create_spec(name: &str, cfg: &RepoConfig) -> CreateRepo {
    CreateRepo {
        name: name.to_string(),
        description: cfg.description.clone(),
        homepage: cfg.homepage.clone(),
        private: cfg.visibility == Some(Visibility::Private),
    }
}

// --- small helpers ----------------------------------------------------------

fn push_bool(
    patch: &mut Map<String, Value>,
    changes: &mut Vec<Change>,
    scope: &str,
    config_field: &str,
    api_field: &str,
    declared: Option<bool>,
    current: bool,
) {
    if let Some(d) = declared
        && d != current
    {
        patch.insert(api_field.to_string(), Value::Bool(d));
        changes.push(Change::new(
            scope,
            config_field,
            Some(current.to_string()),
            d.to_string(),
        ));
    }
}

fn push_string(
    patch: &mut Map<String, Value>,
    changes: &mut Vec<Change>,
    scope: &str,
    field: &str,
    declared: &Option<String>,
    current: &Option<String>,
) {
    if let Some(d) = declared
        && current.as_deref() != Some(d.as_str())
    {
        patch.insert(field.to_string(), Value::String(d.clone()));
        changes.push(Change::new(scope, field, current.clone(), d.clone()));
    }
}

fn push_choice(
    patch: &mut Map<String, Value>,
    changes: &mut Vec<Change>,
    scope: &str,
    config_field: &str,
    api_field: &str,
    declared: Option<&str>,
    current: Option<&str>,
) {
    let Some(declared) = declared else {
        return;
    };
    if current == Some(declared) {
        return;
    }
    patch.insert(api_field.to_string(), Value::String(declared.to_string()));
    changes.push(Change::new(
        scope,
        config_field,
        current.map(str::to_lowercase),
        declared.to_lowercase(),
    ));
}

fn pair_title_with_message(
    patch: &mut Map<String, Value>,
    message_field: &str,
    title_field: &str,
    current_title: Option<&str>,
) {
    // GitHub requires the commit title whenever the commit message is set, so
    // carry the current title along when only the message was declared.
    if patch.contains_key(message_field)
        && !patch.contains_key(title_field)
        && let Some(title) = current_title
    {
        patch.insert(title_field.to_string(), Value::String(title.to_string()));
    }
}

fn visibility_str(v: Visibility) -> String {
    match v {
        Visibility::Public => "public",
        Visibility::Private => "private",
        Visibility::Internal => "internal",
    }
    .to_string()
}

fn allowed_actions_str(v: AllowedActions) -> String {
    match v {
        AllowedActions::All => "all",
        AllowedActions::LocalOnly => "local_only",
        AllowedActions::Selected => "selected",
    }
    .to_string()
}

fn workflow_permission_str(v: WorkflowPermission) -> String {
    match v {
        WorkflowPermission::Read => "read",
        WorkflowPermission::Write => "write",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        ActionsConfig, FeaturesConfig, MergeCommitMessage, MergeCommitTitle, MergeConfig,
        PullRequestConfig, PullRequestCreationPolicy, RefNameCondition, SelectedActionsConfig,
        SquashCommitTitle, SquashConfig, Toggle, WorkflowPermission,
    };
    use serde_json::json;

    fn toggle(enable: bool) -> Option<Toggle> {
        Some(Toggle {
            enable: Some(enable),
        })
    }

    fn merge(enable: bool) -> Option<MergeConfig> {
        Some(MergeConfig {
            enable: Some(enable),
            ..Default::default()
        })
    }

    #[test]
    fn repository_name_defaults_to_the_key_and_can_be_overridden() {
        assert_eq!(repo_name("label", &RepoConfig::default()), "label");
        let cfg = RepoConfig {
            name: Some("actual".into()),
            ..Default::default()
        };
        assert_eq!(repo_name("label", &cfg), "actual");
    }

    #[test]
    fn settings_emit_only_declared_changes() {
        let cfg = RepoConfig {
            features: Some(FeaturesConfig {
                wiki: toggle(false),
                ..Default::default()
            }),
            pull: Some(PullRequestConfig {
                merge: merge(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert_eq!(patch.len(), 2);
        assert_eq!(patch.get("has_wiki"), Some(&Value::Bool(false)));
        assert_eq!(patch.get("allow_merge_commit"), Some(&Value::Bool(false)));
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn settings_skip_values_that_already_match_defaults() {
        let cfg = RepoConfig {
            features: Some(FeaturesConfig {
                wiki: toggle(true),
                issues: toggle(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert!(patch.is_empty(), "unexpected patch: {patch:?}");
        assert!(changes.is_empty());
    }

    #[test]
    fn settings_map_visibility_to_private_flag() {
        let cfg = RepoConfig {
            visibility: Some(Visibility::Private),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert_eq!(patch.get("private"), Some(&Value::Bool(true)));
        assert_eq!(changes[0].field, "visibility");
    }

    #[test]
    fn merge_and_squash_commit_text_is_reconciled() {
        let cfg = RepoConfig {
            pull: Some(PullRequestConfig {
                merge: Some(MergeConfig {
                    commit_title: Some(MergeCommitTitle::PrTitle),
                    commit_message: Some(MergeCommitMessage::Blank),
                    ..Default::default()
                }),
                squash: Some(SquashConfig {
                    commit_title: Some(SquashCommitTitle::CommitOrPrTitle),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert_eq!(
            patch.get("merge_commit_title"),
            Some(&Value::String("PR_TITLE".into()))
        );
        assert_eq!(
            patch.get("merge_commit_message"),
            Some(&Value::String("BLANK".into()))
        );
        assert_eq!(
            patch.get("squash_merge_commit_title"),
            Some(&Value::String("COMMIT_OR_PR_TITLE".into()))
        );
        assert_eq!(changes.len(), 3);
    }

    #[test]
    fn declared_message_carries_the_current_title() {
        let cfg = RepoConfig {
            pull: Some(PullRequestConfig {
                merge: Some(MergeConfig {
                    commit_message: Some(MergeCommitMessage::Blank),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = Repo {
            merge_commit_title: Some("PR_TITLE".into()),
            merge_commit_message: Some("PR_BODY".into()),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &repo);
        assert_eq!(
            patch.get("merge_commit_message"),
            Some(&Value::String("BLANK".into()))
        );
        assert_eq!(
            patch.get("merge_commit_title"),
            Some(&Value::String("PR_TITLE".into()))
        );
        assert_eq!(
            changes.len(),
            1,
            "only the message is a user-visible change"
        );
    }

    #[test]
    fn commit_text_matching_github_is_left_alone() {
        let cfg = RepoConfig {
            pull: Some(PullRequestConfig {
                merge: Some(MergeConfig {
                    commit_title: Some(MergeCommitTitle::MergeMessage),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = Repo {
            merge_commit_title: Some("MERGE_MESSAGE".into()),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &repo);
        assert!(patch.is_empty(), "unexpected patch: {patch:?}");
        assert!(changes.is_empty());
    }

    #[test]
    fn pull_request_availability_and_creation_policy_are_reconciled() {
        let cfg = RepoConfig {
            pull: Some(PullRequestConfig {
                enable: Some(false),
                creation_policy: Some(PullRequestCreationPolicy::CollaboratorsOnly),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert_eq!(patch.get("has_pull_requests"), Some(&Value::Bool(false)));
        assert_eq!(
            patch.get("pull_request_creation_policy"),
            Some(&Value::String("collaborators_only".into()))
        );
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn matching_pull_request_policy_is_left_alone() {
        let cfg = RepoConfig {
            pull: Some(PullRequestConfig {
                enable: Some(true),
                creation_policy: Some(PullRequestCreationPolicy::All),
                ..Default::default()
            }),
            ..Default::default()
        };
        let repo = Repo {
            has_pull_requests: Some(true),
            pull_request_creation_policy: Some("all".into()),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &repo);
        assert!(patch.is_empty(), "unexpected patch: {patch:?}");
        assert!(changes.is_empty());
    }

    #[test]
    fn repository_flags_are_reconciled() {
        let cfg = RepoConfig {
            allow_forking: Some(false),
            pull: Some(PullRequestConfig {
                web_commit_signoff_required: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (patch, changes) = settings_patch(&cfg, &Repo::default());
        assert_eq!(patch.get("allow_forking"), Some(&Value::Bool(false)));
        assert_eq!(
            patch.get("web_commit_signoff_required"),
            Some(&Value::Bool(true))
        );
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn topics_are_order_insensitive() {
        let cfg = RepoConfig {
            topics: Some(vec!["b".into(), "a".into()]),
            ..Default::default()
        };
        let current = vec!["a".to_string(), "b".to_string()];
        assert!(topics_change(&cfg, &current).is_none());
    }

    #[test]
    fn topics_report_additions() {
        let cfg = RepoConfig {
            topics: Some(vec!["a".into(), "b".into()]),
            ..Default::default()
        };
        let change = topics_change(&cfg, &["a".to_string()]).unwrap();
        assert_eq!(change.from.as_deref(), Some("a"));
        assert_eq!(change.to, "a, b");
    }

    #[test]
    fn actions_selected_policy_produces_permissions_and_allowlist() {
        let cfg = ActionsConfig {
            policy: Some(AllowedActions::Selected),
            selected: Some(SelectedActionsConfig {
                patterns: Some(vec!["actions/*".into()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let plan = plan_actions(
            &cfg,
            ActionsPermissions::default(),
            WorkflowPermissions::default(),
            SelectedActions::default(),
        )
        .expect("expected an actions plan");
        assert!(plan.permissions.is_some());
        assert!(plan.selected.is_some());
    }

    #[test]
    fn create_spec_is_minimal_and_empty() {
        let spec = build_create_spec("new", &RepoConfig::default());
        assert_eq!(spec.name, "new");
        assert!(!spec.private);
        assert_eq!(spec.description, None);
    }

    #[test]
    fn create_spec_honours_metadata() {
        let cfg = RepoConfig {
            description: Some("desc".into()),
            visibility: Some(Visibility::Private),
            ..Default::default()
        };
        let spec = build_create_spec("new", &cfg);
        assert_eq!(spec.description.as_deref(), Some("desc"));
        assert!(spec.private);
    }

    fn rule(rule_type: &str) -> Rule {
        Rule {
            rule_type: rule_type.to_string(),
            parameters: None,
        }
    }

    #[test]
    fn ruleset_is_created_when_absent() {
        let cfg = RulesetConfig {
            rules: Some(vec![rule("creation"), rule("deletion")]),
            ..Default::default()
        };
        let plan = plan_ruleset("main", "main", &cfg, None).expect("a new ruleset is planned");
        assert_eq!(plan.id, None);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0].field, "create");
        assert_eq!(plan.body["target"], "branch");
        assert_eq!(plan.body["enforcement"], "active");
        assert_eq!(plan.body["rules"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn ruleset_with_no_differences_is_skipped() {
        let cfg = RulesetConfig {
            target: Some(RulesetTarget::Branch),
            enforcement: Some(Enforcement::Active),
            conditions: Some(RulesetConditions {
                ref_name: Some(RefNameCondition {
                    include: Some(vec!["refs/heads/main".into()]),
                    exclude: None,
                }),
            }),
            rules: Some(vec![rule("deletion")]),
            ..Default::default()
        };
        let current = Ruleset {
            id: 7,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: Some(json!({
                "ref_name": { "include": ["refs/heads/main"], "exclude": [] }
            })),
            rules: Some(vec![json!({ "type": "deletion" })]),
        };
        assert!(plan_ruleset("main", "main", &cfg, Some(&current)).is_none());
    }

    #[test]
    fn ruleset_ignores_extra_live_parameters() {
        let cfg = RulesetConfig {
            rules: Some(vec![Rule {
                rule_type: "commit_message_pattern".into(),
                parameters: Some(
                    json!({ "operator": "starts_with", "pattern": "feat" })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            }]),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: None,
            rules: Some(vec![json!({
                "type": "commit_message_pattern",
                "parameters": {
                    "name": "Conventional commits",
                    "operator": "starts_with",
                    "pattern": "feat"
                }
            })]),
        };
        assert!(plan_ruleset("main", "main", &cfg, Some(&current)).is_none());
    }

    #[test]
    fn undeclared_live_bypass_actors_are_reported_as_notices() {
        let cfg = RulesetConfig {
            target: Some(RulesetTarget::Branch),
            enforcement: Some(Enforcement::Active),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: Some(vec![json!({
                "actor_id": 5,
                "actor_type": "RepositoryRole",
                "bypass_mode": "always"
            })]),
            conditions: None,
            rules: None,
        };
        let notices = ruleset_notices("main", &cfg, &current);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].scope, "rulesets.main");
        assert_eq!(notices[0].field, "bypass_actors");
        assert!(notices[0].message.contains("RepositoryRole"));
    }

    #[test]
    fn declared_or_empty_bypass_actors_are_not_noticed() {
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: Some(vec![json!({
                "actor_type": "OrganizationAdmin",
                "bypass_mode": "always"
            })]),
            conditions: None,
            rules: None,
        };
        let declared = RulesetConfig {
            target: Some(RulesetTarget::Branch),
            enforcement: Some(Enforcement::Active),
            bypass_actors: Some(Vec::new()),
            ..Default::default()
        };
        assert!(ruleset_notices("main", &declared, &current).is_empty());

        let mut empty_live = current;
        empty_live.bypass_actors = Some(Vec::new());
        assert!(ruleset_notices("main", &declared, &empty_live).is_empty());
    }

    #[test]
    fn undeclared_rules_and_ref_name_lists_are_reported_as_notices() {
        let cfg = RulesetConfig {
            target: Some(RulesetTarget::Branch),
            enforcement: Some(Enforcement::Active),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: Some(json!({
                "ref_name": {
                    "include": ["~DEFAULT_BRANCH"],
                    "exclude": ["refs/heads/dev"]
                }
            })),
            rules: Some(vec![json!({ "type": "deletion" })]),
        };
        let notices = ruleset_notices("main", &cfg, &current);
        let fields: Vec<&str> = notices.iter().map(|notice| notice.field.as_str()).collect();
        assert_eq!(fields, ["rules", "conditions.ref_name"]);
    }

    #[test]
    fn only_undeclared_ref_name_sides_are_reported() {
        let cfg = RulesetConfig {
            target: Some(RulesetTarget::Branch),
            enforcement: Some(Enforcement::Active),
            conditions: Some(RulesetConditions {
                ref_name: Some(RefNameCondition {
                    include: Some(vec!["~DEFAULT_BRANCH".into()]),
                    exclude: None,
                }),
            }),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: Some(json!({
                "ref_name": {
                    "include": ["~DEFAULT_BRANCH"],
                    "exclude": ["refs/heads/dev"]
                }
            })),
            rules: None,
        };
        let notices = ruleset_notices("main", &cfg, &current);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].field, "conditions.ref_name.exclude");
        assert!(notices[0].message.contains("refs/heads/dev"));
    }

    #[test]
    fn undeclared_live_rulesets_are_reported_by_name() {
        let summary = RulesetSummary {
            id: 7,
            name: "release".into(),
        };
        let notice = undeclared_ruleset_notice(&summary);
        assert_eq!(notice.scope, "rulesets");
        assert_eq!(notice.field, "release");
        assert!(notice.message.contains("id 7"));
    }

    #[test]
    fn undeclared_live_topics_are_reported() {
        let cfg = RepoConfig::default();
        let topics = vec!["rust".to_string(), "nix".to_string()];
        let notice = topics_notice(&cfg, &topics).expect("expected a notice");
        assert_eq!(notice.field, "topics");
        assert!(notice.message.contains("rust, nix"));
        assert!(topics_notice(&cfg, &[]).is_none());
        let declared = RepoConfig {
            topics: Some(Vec::new()),
            ..Default::default()
        };
        assert!(topics_notice(&declared, &topics).is_none());
    }

    #[test]
    fn undeclared_action_allow_list_patterns_are_reported() {
        let cfg = ActionsConfig {
            enable: Some(true),
            policy: Some(AllowedActions::Selected),
            selected: Some(SelectedActionsConfig {
                github_owned: Some(true),
                verified: Some(false),
                patterns: None,
            }),
            default_token_permissions: Some(WorkflowPermission::Read),
            allow_pr_approval: Some(false),
        };
        let perms = ActionsPermissions {
            enabled: true,
            allowed_actions: AllowedActions::Selected,
        };
        let wf = WorkflowPermissions {
            default_workflow_permissions: WorkflowPermission::Read,
            can_approve_pull_request_reviews: false,
        };
        let sel = SelectedActions {
            patterns_allowed: vec!["actions/*".into()],
            ..Default::default()
        };
        let notices = actions_notices(Some(&cfg), perms, wf, &sel);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].scope, "actions.selected");
        assert_eq!(notices[0].field, "patterns");
        assert!(notices[0].message.contains("actions/*"));
    }

    #[test]
    fn undeclared_scalar_settings_are_reported() {
        let repo = Repo {
            private: true,
            description: Some("live description".into()),
            has_wiki: Some(false),
            has_pull_requests: Some(false),
            pull_request_creation_policy: Some("collaborators_only".into()),
            allow_auto_merge: Some(true),
            ..Default::default()
        };
        let notices = settings_notices(&RepoConfig::default(), &repo);
        let fields: Vec<String> = notices
            .iter()
            .map(|notice| {
                if notice.scope.is_empty() {
                    notice.field.clone()
                } else {
                    format!("{}.{}", notice.scope, notice.field)
                }
            })
            .collect();
        assert!(fields.iter().any(|field| field == "visibility"));
        assert!(fields.iter().any(|field| field == "description"));
        assert!(fields.iter().any(|field| field == "features.wiki.enable"));
        assert!(fields.iter().any(|field| field == "pull.enable"));
        assert!(fields.iter().any(|field| field == "pull.creation_policy"));
        assert!(fields.iter().any(|field| field == "pull.auto_merge"));
    }

    #[test]
    fn ruleset_update_replaces_rules_but_keeps_undeclared_fields() {
        let cfg = RulesetConfig {
            enforcement: Some(Enforcement::Disabled),
            rules: Some(vec![rule("creation")]),
            ..Default::default()
        };
        let current = Ruleset {
            id: 9,
            name: "main".into(),
            target: Some("tag".into()),
            enforcement: "active".into(),
            bypass_actors: Some(vec![json!({
                "actor_type": "OrganizationAdmin",
                "bypass_mode": "always"
            })]),
            conditions: Some(json!({
                "ref_name": { "include": ["refs/tags/*"], "exclude": [] }
            })),
            rules: Some(vec![json!({ "type": "deletion" })]),
        };
        let plan = plan_ruleset("main", "main", &cfg, Some(&current)).expect("expected update");
        assert_eq!(plan.id, Some(9));
        assert_eq!(plan.body["target"], "tag");
        assert_eq!(plan.body["enforcement"], "disabled");
        assert_eq!(plan.body["rules"], json!([{ "type": "creation" }]));
        assert_eq!(
            plan.body["bypass_actors"],
            json!([{ "actor_type": "OrganizationAdmin", "bypass_mode": "always" }])
        );
        assert!(plan.body["conditions"].is_object());
    }

    #[test]
    fn ruleset_conditions_merge_declared_side_only() {
        let cfg = RulesetConfig {
            conditions: Some(RulesetConditions {
                ref_name: Some(RefNameCondition {
                    include: Some(vec!["refs/heads/release/*".into()]),
                    exclude: None,
                }),
            }),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: Some(json!({
                "ref_name": { "include": ["refs/heads/main"], "exclude": ["refs/heads/dev"] }
            })),
            rules: None,
        };
        let plan = plan_ruleset("main", "main", &cfg, Some(&current)).expect("expected update");
        assert_eq!(
            plan.body["conditions"],
            json!({
                "ref_name": {
                    "include": ["refs/heads/release/*"],
                    "exclude": ["refs/heads/dev"]
                }
            })
        );
    }

    #[test]
    fn ruleset_create_defaults_missing_ref_name_side_to_empty_list() {
        // Declaring only `include` must still send an `exclude` key.
        let include_only = RulesetConfig {
            conditions: Some(RulesetConditions {
                ref_name: Some(RefNameCondition {
                    include: Some(vec!["~DEFAULT_BRANCH".into()]),
                    exclude: None,
                }),
            }),
            rules: Some(vec![rule("deletion")]),
            ..Default::default()
        };
        let plan =
            plan_ruleset("main", "main", &include_only, None).expect("a new ruleset is planned");
        assert_eq!(
            plan.body["conditions"],
            json!({
                "ref_name": {
                    "include": ["~DEFAULT_BRANCH"],
                    "exclude": []
                }
            })
        );

        // ... and declaring only `exclude` must still send `include`.
        let exclude_only = RulesetConfig {
            conditions: Some(RulesetConditions {
                ref_name: Some(RefNameCondition {
                    include: None,
                    exclude: Some(vec!["refs/heads/dev".into()]),
                }),
            }),
            rules: Some(vec![rule("deletion")]),
            ..Default::default()
        };
        let plan =
            plan_ruleset("main", "main", &exclude_only, None).expect("a new ruleset is planned");
        assert_eq!(
            plan.body["conditions"],
            json!({
                "ref_name": {
                    "include": [],
                    "exclude": ["refs/heads/dev"]
                }
            })
        );
    }

    #[test]
    fn ruleset_create_without_ref_name_omits_conditions() {
        let cfg = RulesetConfig {
            rules: Some(vec![rule("deletion")]),
            ..Default::default()
        };
        let plan = plan_ruleset("main", "main", &cfg, None).expect("a new ruleset is planned");
        assert!(plan.body.get("conditions").is_none());
    }

    #[test]
    fn ruleset_arrays_compare_order_insensitively() {
        let cfg = RulesetConfig {
            rules: Some(vec![rule("deletion"), rule("creation")]),
            ..Default::default()
        };
        let current = Ruleset {
            id: 1,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: None,
            conditions: None,
            rules: Some(vec![
                json!({ "type": "creation" }),
                json!({ "type": "deletion" }),
            ]),
        };
        assert!(plan_ruleset("main", "main", &cfg, Some(&current)).is_none());
    }

    #[test]
    fn default_mode_requires_visibility() {
        let api = HttpApi::new("token", "http://localhost").unwrap();
        let error = plan_repo(&api, "me", "repo", &RepoConfig::default(), false, true)
            .expect_err("visibility must be required");
        assert!(error.to_string().contains("visibility"), "{error}");
    }

    #[test]
    fn authoritative_config_fills_github_defaults() {
        let cfg = complete_repo_config(&RepoConfig::default());

        assert_eq!(cfg.visibility, Some(Visibility::Public));
        assert_eq!(cfg.description.as_deref(), Some(""));
        assert_eq!(cfg.homepage.as_deref(), Some(""));
        assert_eq!(cfg.topics, Some(Vec::new()));
        assert_eq!(cfg.is_template, Some(false));
        assert_eq!(cfg.is_archived, Some(false));
        assert_eq!(cfg.allow_forking, Some(true));

        let features = cfg.features.as_ref().expect("features are completed");
        assert_eq!(features.wiki.as_ref().unwrap().enable, Some(true));
        assert_eq!(features.issues.as_ref().unwrap().enable, Some(true));
        assert_eq!(features.projects.as_ref().unwrap().enable, Some(true));
        assert_eq!(features.discussions.as_ref().unwrap().enable, Some(false));

        let pull = cfg.pull.as_ref().expect("pull is completed");
        assert_eq!(pull.enable, Some(true));
        assert_eq!(pull.creation_policy, Some(PullRequestCreationPolicy::All));
        let merge = pull.merge.as_ref().expect("merge is completed");
        assert_eq!(merge.enable, Some(true));
        assert_eq!(merge.commit_title, Some(MergeCommitTitle::MergeMessage));
        assert_eq!(merge.commit_message, Some(MergeCommitMessage::PrTitle));
        let squash = pull.squash.as_ref().expect("squash is completed");
        assert_eq!(squash.enable, Some(true));
        assert_eq!(
            squash.commit_title,
            Some(SquashCommitTitle::CommitOrPrTitle)
        );
        assert_eq!(
            squash.commit_message,
            Some(crate::config::SquashCommitMessage::CommitMessages)
        );
        assert_eq!(pull.rebase.as_ref().unwrap().enable, Some(true));
        assert_eq!(pull.auto_merge, Some(false));
        assert_eq!(pull.delete_branch_on_merge, Some(false));
        assert_eq!(pull.update_branch, Some(false));
        assert_eq!(pull.web_commit_signoff_required, Some(false));

        let actions = cfg.actions.as_ref().expect("actions are completed");
        assert_eq!(actions.enable, Some(true));
        assert_eq!(actions.policy, Some(AllowedActions::All));
        assert!(actions.selected.is_none());
        assert_eq!(
            actions.default_token_permissions,
            Some(WorkflowPermission::Read)
        );
        assert_eq!(actions.allow_pr_approval, Some(false));

        assert!(
            cfg.rulesets
                .as_ref()
                .is_some_and(|rulesets| rulesets.is_empty())
        );
    }

    #[test]
    fn authoritative_config_keeps_declared_values() {
        let cfg = complete_repo_config(&RepoConfig {
            visibility: Some(Visibility::Private),
            allow_forking: Some(false),
            pull: Some(PullRequestConfig {
                squash: Some(SquashConfig {
                    enable: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            actions: Some(ActionsConfig {
                policy: Some(AllowedActions::Selected),
                ..Default::default()
            }),
            ..Default::default()
        });

        assert_eq!(cfg.visibility, Some(Visibility::Private));
        assert_eq!(
            cfg.allow_forking, None,
            "private repositories have no forking setting"
        );
        assert_eq!(
            cfg.pull
                .as_ref()
                .and_then(|pull| pull.squash.as_ref())
                .and_then(|squash| squash.enable),
            Some(false)
        );

        let actions = cfg.actions.as_ref().expect("actions are completed");
        assert_eq!(actions.policy, Some(AllowedActions::Selected));
        let selected = actions
            .selected
            .as_ref()
            .expect("selected policy completes the allow-list");
        assert_eq!(selected.github_owned, Some(true));
        assert_eq!(selected.verified, Some(false));
        assert_eq!(selected.patterns, Some(Vec::new()));
    }

    #[test]
    fn authoritative_ruleset_defaults_to_the_default_branch_and_empty_lists() {
        let cfg = complete_ruleset(&RulesetConfig::default());

        assert_eq!(cfg.target, Some(RulesetTarget::Branch));
        assert_eq!(cfg.enforcement, Some(Enforcement::Active));
        let ref_name = cfg
            .conditions
            .as_ref()
            .and_then(|conditions| conditions.ref_name.as_ref())
            .expect("branch rulesets get default conditions");
        assert_eq!(ref_name.include, Some(vec!["~DEFAULT_BRANCH".to_string()]));
        assert_eq!(ref_name.exclude, Some(Vec::new()));
        assert_eq!(cfg.bypass_actors.as_ref().map(Vec::len), Some(0));
        assert_eq!(cfg.rules.as_ref().map(Vec::len), Some(0));
    }

    #[test]
    fn authoritative_tag_ruleset_defaults_to_every_tag() {
        let cfg = complete_ruleset(&RulesetConfig {
            target: Some(RulesetTarget::Tag),
            ..Default::default()
        });
        assert_eq!(
            cfg.conditions
                .as_ref()
                .and_then(|conditions| conditions.ref_name.as_ref())
                .and_then(|ref_name| ref_name.include.clone()),
            Some(vec!["~ALL".to_string()])
        );
    }

    #[test]
    fn authoritative_push_ruleset_does_not_invent_conditions() {
        let cfg = complete_ruleset(&RulesetConfig {
            target: Some(RulesetTarget::Push),
            ..Default::default()
        });
        assert!(cfg.conditions.is_none());
    }

    #[test]
    fn authoritative_settings_enforce_defaults_and_clear_topics() {
        let cfg = complete_repo_config(&RepoConfig::default());
        let live = Repo {
            description: Some("live".into()),
            homepage: Some("https://live.example".into()),
            has_wiki: Some(false),
            has_issues: Some(false),
            has_projects: Some(false),
            has_discussions: Some(true),
            is_template: Some(true),
            archived: Some(true),
            topics: vec!["live".into()],
            ..Default::default()
        };

        let (patch, _) = settings_patch(&cfg, &live);
        assert_eq!(
            patch.get("description"),
            Some(&Value::String(String::new()))
        );
        assert_eq!(patch.get("homepage"), Some(&Value::String(String::new())));
        assert_eq!(patch.get("has_wiki"), Some(&Value::Bool(true)));
        assert_eq!(patch.get("has_issues"), Some(&Value::Bool(true)));
        assert_eq!(patch.get("has_projects"), Some(&Value::Bool(true)));
        assert_eq!(patch.get("has_discussions"), Some(&Value::Bool(false)));
        assert_eq!(patch.get("is_template"), Some(&Value::Bool(false)));
        assert_eq!(patch.get("archived"), Some(&Value::Bool(false)));
        assert_eq!(topics_change(&cfg, &live.topics).unwrap().to, "");
    }

    #[test]
    fn authoritative_actions_clear_undeclared_patterns() {
        let cfg = complete_actions(Some(&ActionsConfig {
            policy: Some(AllowedActions::Selected),
            ..Default::default()
        }));
        let perms = ActionsPermissions {
            enabled: true,
            allowed_actions: AllowedActions::Selected,
        };
        let sel = SelectedActions {
            patterns_allowed: vec!["actions/*".into()],
            ..Default::default()
        };

        let plan = plan_actions(&cfg, perms, WorkflowPermissions::default(), sel)
            .expect("expected an actions plan");
        let selected = plan.selected.expect("selected actions are planned");
        assert_eq!(selected.patterns_allowed, Vec::<String>::new());
    }

    #[test]
    fn authoritative_ruleset_plan_replaces_undeclared_rules_and_actors() {
        let cfg = complete_ruleset(&RulesetConfig {
            rules: Some(vec![rule("deletion")]),
            ..Default::default()
        });
        let current = Ruleset {
            id: 9,
            name: "main".into(),
            target: Some("branch".into()),
            enforcement: "active".into(),
            bypass_actors: Some(vec![json!({
                "actor_type": "OrganizationAdmin",
                "bypass_mode": "always"
            })]),
            conditions: Some(json!({
                "ref_name": { "include": ["~DEFAULT_BRANCH"], "exclude": [] }
            })),
            rules: Some(vec![
                json!({ "type": "deletion" }),
                json!({ "type": "creation" }),
            ]),
        };

        let plan = plan_ruleset("main", "main", &cfg, Some(&current)).expect("expected update");
        assert_eq!(plan.id, Some(9));
        assert_eq!(plan.body["bypass_actors"], json!([]));
        assert_eq!(plan.body["rules"], json!([{ "type": "deletion" }]));
    }
}
