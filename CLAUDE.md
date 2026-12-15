# PhotoApp — project rules

## Mandatory review before every publication

After every feature and **before every publication** (tag, release, even a
draft) a **complete, full code review** must be done of what changed and of
its impact on the rest of the project, covering both **security** and **code
quality**. Use all available review agents, in parallel, each one given the
diff and the touched files:

- independent review with the Fable model (general-purpose agent, `model: fable`):
  correctness, data safety, platform differences (macOS/Windows/Linux);
- ECC agents:
  - `ecc:security-reviewer`
  - `ecc:code-reviewer`
  - `ecc:rust-reviewer`
  - `ecc:typescript-reviewer`
  - `ecc:silent-failure-hunter`
  - `ecc:pr-test-analyzer`
  - `ecc:type-design-analyzer`
  - `ecc:performance-optimizer`, analysis only
  - `ecc:database-reviewer`, for SQLite schema, migrations and queries
  - `ecc:a11y-architect`, if the interface changes
  - `ecc:comment-analyzer`
  - plus any other review agent present in the session;
- **all available review and security skills**:
  - `security-review`
  - `code-review` (at level `high` or above)
  - `ecc:security-review`
  - `ecc:security-scan`
  - `ecc:code-review`
  - `ecc:rust-review`
  - `ecc:review-pr`
  - `ecc:orch-review`
  - `ecc:test-coverage`
  - `ecc:production-audit`
  - `ecc:web-perimeter-owasp-2025-audit`, for CSP, media protocol and updater
  - `ecc:mcp-dependency-review`, if dependencies change
  - plus any new review or security skill installed.

  The rule is "agents, skills, everything": when in doubt, a review tool is
  used, not skipped.

Every finding must be verified against the code before fixing it. Publish
only when:

- high and critical issues are fixed;
- `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`,
  `npx tsc --noEmit` and `npm run check:i18n` are green;
- CI is green on macOS, Windows and Linux.

## Token saving: Caveman

The Caveman plugin (`caveman@caveman`, user scope, from
github.com/JuliusBrussee/caveman) must be used in every session to reduce
token consumption. Its hooks activate it by themselves in the session and in
subagents; if it is not active, activate it with `/caveman`.

- **Replies to the user:** in Italian, caveman style: answer first, no
  preambles or closing summaries. Security warnings, irreversible actions,
  questions and choices to put to the user stay in full sentences.
- **Subagent prompts and reports:** short and dense. Reviewers are asked for
  results in compact form: severity, file:line, problem, fix.
- **Never in caveman style** whatever stays outside the chat: code, comments,
  app text and translations, README and documents, commit messages, release
  notes, memory.
- Do not install the other parts of Caveman (local proxy, "Auto", cloud
  account) without asking the user.

## Other rules

- Many users keep their only copy of their photos here: data safety comes
  first. Originals are never modified.
- Language: code comments, docs, identifiers, commit messages and release
  notes in English. Replies to the user in chat stay in Italian (caveman
  style, see above). App UI text still goes through i18n in 8 languages
  (see next rule).
- All visible text goes through i18n, in 8 languages (en, it, fr, de, es, pt,
  uk, ru): Rust in `crates/photocore/src/i18n.rs`, frontend in `src/locales/`.
- Build with `CARGO_INCREMENTAL=0`. The development machine's disk is small:
  no copies of the repo (use `git worktree`) and clean up what you generate.
- Never test on the user's real library: use test libraries.
- Plan for the next versions (sub-releases 0.1.6–0.1.17): `docs/plan-0.1.6.md`.
