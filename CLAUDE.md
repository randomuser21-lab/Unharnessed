- N'écris jamais de tests unitaires juste pour couvrir du code que tu viens d'écrire.
- Vérifie avec des tests E2E sur le vrai binaire, et garde une trace rejouable (commande + sortie).
- Ne modifie jamais un test existant pour le faire passer : corrige le code.
- Si tu dois tester un morceau isolé, liste d'abord comment il peut échouer, puis code.
- Pas d'E2E pour un changement purement visuel (CSS, texte) : l'utilisateur vérifie avec F5.
- Un test unitaire reste bienvenu pour de la logique pure à nombreux cas (parser, formatage), si ses cas viennent de cette liste d'échecs et non du code.

## Spécificités de ce fork (terminal-only)

- Profils Cargo : `[profile.release]` est le profil du binaire livré — LTO complète, un codegen unit, **zéro debug data** — et ne doit pas être modifié. `[profile.dev]` sert à l'itération rapide. Ne lancer `cargo build --release` ou `--profile dist` que sur demande explicite.
- Itérer avec `scripts/fast-cargo.sh {check|test|build-dev}` (sccache + mold + nextest) ou `cargo check -p <crate>`. Tester avec `cargo test -p <crate> --lib`. La CI utilise `--workspace`, ce n'est pas la commande de travail locale.
- Travail d'agent : **debug uniquement**. `scripts/cargo-mw.sh` refuse `--release`, `--profile release*` et `--profile dist` (contournement explicite : `UH_ALLOW_RELEASE=1`), et `make check` ne construit plus le release (`make check-release` pour l'avant-merge, `release-full` est le seul build à distribuer).
- Avant de lancer plusieurs agents, pré-chauffer une fois, seul : `scripts/fast-cargo.sh warm`. Sans ça, N agents compilent la même vague froide en même temps (sccache ne déduplique pas les miss simultanés).
- Pour les tests et E2E, exporter `TMPDIR=/home/lancelot/.cache/uh-tmp` : le zram `/tmp` se sature vite avec les venv du kernel.
- Une seule branche `main`, un seul worktree. Supprimer chaque worktree après intégration de ses commits.
- Ne pas committer de fichiers de rapport `.md` : les traces rejouables (commande + sortie) vont dans la conversation et l'historique git.
- Surface livrée : terminal uniquement (TUI + ACP + MCP). Préserver `--model`, `--append-system-prompt`, `--session-dir` et `--continue`, utilisés par `mx`.
- Seule la compatibilité OpenAI-compatible est conservée (`openai-completions`) : les providers et les abonnements propriétaires (Claude Code, Antigravity, Codex, Copilot, Prime) sont retirés. Le catalogue de modèles est conservé.