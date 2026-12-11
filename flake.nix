{
  description = "Declare GitHub repository settings in Nix and sync them through the GitHub API";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crate2nix = {
      url = "github:nix-community/crate2nix";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.cachix.inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      flake-utils,
      rust-overlay,
      crate2nix,
      ...
    }:
    let
      lib = import ./nix/lib.nix;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
    in
    {
      # Downstream flakes use `nixit.lib.githubRepository`.
      inherit lib;

      # `nixit`'s own repository settings (read by `--flake .#nixit`).
      githubRepositories.nixit = lib.githubRepository {
        owner = "serephus";
        name = "nixit";

        description = "Declare GitHub repository settings in Nix and sync them through the GitHub API";
        homepage = "https://github.com/serephus/nixit";
        topics = [
          "github"
          "nix"
          "rust"
          "configuration"
        ];
        visibility = "public";

        features = {
          wiki.enable = false;
          issues.enable = true;
          projects.enable = false;
          discussions.enable = false;
        };

        is_template = false;
        is_archived = false;

        pull = {
          merge.enable = true;
          squash.enable = false;
          rebase.enable = false;
          auto_merge = true;
          delete_branch_on_merge = true;
          update_branch = true;
        };

        actions = {
          enable = true;
          policy = "all";
          default_token_permissions = "read";
          allow_pr_approval = false;
        };
        rulesets = {
          main = {
            enforcement = "active";
            conditions.ref_name.include = [ "~DEFAULT_BRANCH" ];
            rules = [
              { type = "deletion"; }
              { type = "non_fast_forward"; }
            ];
          };
          pr = {
            enforcement = "active";
            bypass_actors = [
              {
                actor_id = 10562;
                actor_type = "integration";
                bypass_mode = "exempt";
              }
            ];
            conditions.ref_name.include = [ "~DEFAULT_BRANCH" ];
            rules = [
              {
                type = "required_status_checks";
                parameters = {
                  strict_required_status_checks_policy = true;
                  required_status_checks = [
                    { "context" = "Nix Build"; }
                    { "context" = "ubuntu-latest-x86_64-unknown-linux-gnu-nightly"; }
                    { "context" = "ubuntu-latest-x86_64-unknown-linux-gnu-stable"; }
                    { "context" = "Mergify Merge Protections"; integration_id = 10562; }
                  ];
                };
              }
            ];
          };
        };
      };
    }
    // flake-utils.lib.eachSystem systems (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        rust = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
          ];
        };
        rustBuild = pkgs.rust-bin.stable.latest.minimal;

        cargoNix = pkgs.callPackage (crate2nix.tools.${system}.generatedCargoNix {
          name = "nixit";
          src = ./.;
        }) {
          buildRustCrateForPkgs =
            pkgs':
            pkgs'.buildRustCrate.override {
              rustc = rustBuild;
              cargo = rustBuild;
            };
        };
      in
      {
        packages = rec {
          default = nixit;
          nixit = (cargoNix.rootCrate.build).overrideAttrs (old: {
            nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.pkg-config ];
          });
        };

        devShells.default = pkgs.mkShell {
          name = "nixit";
          packages = [
            rust
            pkgs.pkg-config
            pkgs.stdenv.cc
          ];
        };

        formatter = pkgs.nixfmt;
      }
    );
}
