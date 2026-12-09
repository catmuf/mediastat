# MediaStat Repository Guidelines

## Repository Language (English Only)
- Keep all repository content in **English**: git commit messages, `README.md`, documentation, CLI help text, and code comments.
- Exception: Intentional runtime internationalization (`ES` / `EN`) strings inside `mediastat_core::t(...)` / `t_for(...)` and `i18n` tests must preserve both Spanish and English translations.

## Git Commits & README Synchronization
- Group changes into clean, logical, atomic commits using English Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `chore:`, `test:`).
- Before creating **every commit**, check whether `README.md` needs to be updated to reflect the changes in that commit (new or removed features, CLI flags/subcommands, keyboard shortcuts, architecture, or build instructions).
- Include any required `README.md` updates in the same commit so documentation stays in sync at every point in git history.

## App Versioning
- Before building a release binary or committing user-facing changes (features, fixes, or performance improvements), check whether the application version number needs to be bumped using Semantic Versioning (`MAJOR.MINOR.PATCH`: bump `PATCH` for fixes/polish/performance, `MINOR` for new features, `MAJOR` for breaking changes).
- Keep the version synchronized across **all** workspace locations in the same commit:
  - `Cargo.toml` (`[workspace.package] version`, inherited by all crates via `version.workspace = true`).
  - `README.md` (title heading).
  - GUI/CLI user-facing version strings in `crates/mediastat-gui/src/app.rs` (window title, Help menu, splash heading, About dialog) and `crates/mediastat-cli/src/main.rs` (banner) — prefer deriving runtime strings from `env!("CARGO_PKG_VERSION")` so they cannot drift from `Cargo.toml`.

## Remote & Pushing
- Primary remote (`origin`): `git@github.com:catmuf/mediastat.git`
- Default branch: `main`
- **Always commit and push every completed change**: After finishing any requested repository modification (code, docs, config, or rules), automatically create a clean atomic Conventional Commit (with synchronized `README.md` and version bump when applicable) and run `git push origin main` without waiting to be asked.
- Before committing and pushing Rust code changes, verify the workspace passes `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`, and check `git status` to ensure no build artifacts or temporary files are staged. Never push failing builds or unrequested work.
