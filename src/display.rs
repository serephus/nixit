//! Human-readable output for `nixit --dry-run`.

use colored::Colorize;

use crate::plan::{Notice, RepoPlan};

/// Print the plan, grouped by repository. Repositories with no differences are
/// omitted so the output stays focused. With `verbose`, live settings that the
/// configuration does not manage are reported as well.
pub fn print_plan(plans: &[RepoPlan], verbose: bool) {
    let mut any = false;

    for plan in plans {
        let has_notices = verbose && plan.has_notices();
        if !plan.has_changes() && !has_notices {
            continue;
        }
        any = true;
        let target = format!("{}/{}", plan.owner, plan.repo);
        if plan.exists {
            println!("\n{} {}", "~".yellow().bold(), target.bold());
        } else {
            println!("\n{} {}", "+".green().bold(), target.bold());
        }
        for change in &plan.changes {
            let from = change.from.as_deref().unwrap_or("(unset)");
            let path = if change.scope.is_empty() {
                change.field.clone()
            } else {
                format!("{}.{}", change.scope, change.field)
            };
            println!(
                "    {}: {} {} {}",
                path,
                from.dimmed(),
                "->".dimmed(),
                change.to.green()
            );
        }
        if verbose {
            print_notices(&plan.notices);
        }
    }

    if any {
        println!();
    } else {
        println!("\n{}", "No changes.".green());
    }
}

/// Print live values that the configuration does not manage. These are shown
/// for awareness only and are never applied.
pub fn print_notices(notices: &[Notice]) {
    for notice in notices {
        let path = if notice.scope.is_empty() {
            notice.field.clone()
        } else {
            format!("{}.{}", notice.scope, notice.field)
        };
        println!(
            "    {} {}: {}",
            "!".yellow().bold(),
            path,
            notice.message.dimmed(),
        );
    }
}
