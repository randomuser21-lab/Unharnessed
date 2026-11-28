# Suppression de la surface VS Code / webview

Ce fork ne garde que le terminal : TUI (`uh-tui`), ACP (`uh-daemon`), noyau
Python, MCP stdio, skills, archives et installateurs. `mx` (`~/mx`) pilote
`unharnessed "<task>"` dans tmux, lit le pane, épingle le modèle avec
`--model` et relance avec `--continue` + `--session-dir` ; ce chemin est
vérifié en E2E plus bas.

Commit de la suppression : `747991349` — *Only the terminal survives: the VS
Code extension and webview are gone*.

## Contraintes confirmées

- **Catalogue et `--model` intacts** : aucun fichier de `crates/uh-models/**`,
  ni les catalogues JSON, ni le refresh réseau n'ont été touchés. Le E2E
  épingle `--model faux-1` et la résolution passe par le catalogue.
- **Abonnements intacts** : `crates/uh-ai/src/client_versions.rs` et les flux
  OAuth n'ont pas été modifiés. Les en-têtes `*Editor-Version: vscode/1.136.1*`
  et `*Copilot-Integration-Id: vscode-chat*` restent : ce sont des valeurs
  de protocole exigées par l'API GitHub Copilot, pas de la compatibilité IDE.
- **`install.sh` / `install.ps1` conservés** : seules les URL de tag de
  release changent (`vscode-v<v>` → `v<v>`), puisque le workflow ne publie
  plus d'extension. Les deux scripts restent installables et testés ; `mx
  doctor` continue de demander un lancement pour le login.

## Ce qui a été supprimé

- `vscode/` **entier, 74 fichiers** : extension host (`src/`), webview React
  (`webview/`), `package.json`/`package-lock.json`, `esbuild.mjs`, tsconfigs,
  `scripts/package.mjs` et `seti.mjs`, tests E2E `test/e2e`, assets (`media/`),
  README du package.
- `.vscode/` **entier, 2 fichiers** : `launch.json` (Extension Development
  Host, `UNHARNESSED_BIN`) et `tasks.json` (watch esbuild de la webview).
- `.github/workflows/extension-release.yml` remplacé par
  `.github/workflows/terminal-release.yml`.
- `.gitignore` : entrées `/vscode/*` et `*.vsix`.
- README principal : badges Marketplace et TypeScript, section VS Code, liens
  `.vsix`, instructions de build npm, lignes de release Trusted Publishing.
  Idem dans `crates/uh-tui/README.md`, `crates/uh-cli/README.md`,
  `crates/uh-daemon/README.md`, `RELEASE-REMOVAL.md`.

`.cursor/BUGBOT.md` est **conservé** : c'est une règle de revue éditeur-agnostique
(qualité du code Rust, direction des dépendances, discipline des tests) qui ne
lance et ne construit ni l'extension ni la webview. Il n'existe aucun autre
fichier de configuration `.cursor/` / `.vscode/`.

## Workflow de release réécrit

`terminal-release.yml` garde la matrice 5 plateformes (darwin-arm64/x64,
linux-arm64/x64, win32-x64), la construction des archives par
`scripts/unharnessed-package.sh` (`tar.gz` + `.sha256`), l'installation de
chaque archive sur son runner (`install.sh`, `install.ps1`, y compris le
contrôle `--version` et le PATH Windows), l'upload des artefacts et la GitHub
release. La version vient désormais de `[workspace.package]` dans `Cargo.toml`
(une seule occurrence non indentée de `^version = "..."`, lue par `sed` dans
les étapes bash et par `Select-String` dans l'étape PowerShell). Le tag est
`v<version>`. Supprimés : build `npm ci` / `.vsix`, upload `vsix-*`, OIDC
`id-token: write`, publication `@vscode/vsce`, référence au Marketplace.
`Makefile` pointe maintenant `actionlint` sur `terminal-release.yml`.

`scripts/unharnessed-package.sh` tire aussi sa version de `Cargo.toml` ;
vérification réelle avec le binaire debug :

```console
$ UNHARNESSED_BIN="$PWD/target/debug/unharnessed" scripts/unharnessed-package.sh '' /tmp/opencode/uh-package-check
/tmp/opencode/uh-package-check/unharnessed-linux-arm64.tar.gz
$ tar -xOf /tmp/opencode/uh-package-check/unharnessed-*.tar.gz unharnessed/package.json
{"name":"unharnessed","version":"0.9.8"}
$ ls /tmp/opencode/uh-package-check
unharnessed-linux-arm64.tar.gz
unharnessed-linux-arm64.tar.gz.sha256
```

Les commentaires/documents qui comparaient la TUI à des fichiers supprimés
(`vscode/webview/*.tsx`, `vscode/src/*.ts`, « extension's … ») ont été
réécrits ; **aucune ligne de code Rust n'a été modifiée** (profils release/dev
et `Cargo.toml` inclus). Aucune dépendance du workspace ne servait uniquement
à l'extension : les dépendances sont inchangées.

## Références restantes et pourquoi

Le présent rapport cite volontairement ces motifs dans ses commandes de
contrôle ; le grep « source + workflows » l'exclut donc.

```console
$ grep -rniE 'vsix|webview|@vscode|esbuild|VS Code' --exclude-dir=.git --exclude-dir=target --exclude=Cargo.lock --exclude=VSCODE-REMOVAL.md .
(no match)
$ grep -rniE 'vscode' --exclude-dir=.git --exclude-dir=target --exclude=Cargo.lock --exclude=VSCODE-REMOVAL.md .
crates/uh-ai/src/models_generated.rs:322: ("Editor-Version", "vscode/1.136.1")
crates/uh-ai/src/models_generated.rs:324: ("Copilot-Integration-Id", "vscode-chat")
... (6 occurrences identiques dans models_generated.rs)
crates/uh-ai/src/oauth/github_copilot.rs:34,36,791,792: idem
$ grep -rniE 'marketplace' --exclude-dir=.git --exclude-dir=target --exclude=Cargo.lock --exclude=VSCODE-REMOVAL.md . | wc -l
45
$ find . -path ./.git -prune -o -iname '*vscode*' -print
(no match)
```

- `vscode/1.136.1` / `vscode-chat` : **en-têtes HTTP d'authentification**
  Copilot, nécessaires aux abonnements (cf. contraintes confirmées).
- `Marketplace` : **le catalogue MCP de Prime**, fonctionnalité vivante de la
  TUI et du noyau (`uh-tui/src/prefs/draw.rs`, `uh-daemon/src/acp/mcp_servers.rs`,
  `crates/uh-core/src/mcp/fetch_lane.rs`, `unharnessed-runtime/src/rlm/mcp.py`,
  E2E). Ce n'est pas le Marketplace VS Code ; renommer le libellé casserait
  les tests E2E de la TUI et n'a rien à voir avec la surface IDE retirée.
  Aucune occurrence ne concerne l'extension ou un workflow.

## Vérifications (trace rejouable)

Toutes les commandes sont lancées depuis ce worktree, avec
`export TMPDIR=/home/lancelot/.cache/uh-tmp`, un seul cargo à la fois, et le
`cargo` du PATH. Aucun build `--release` / `--profile dist` n'a été lancé.

### Checks et tests unitaires

```console
$ cargo check -p uh-cli -p uh-tui -p uh-daemon
   Compiling uh-tui v0.9.8 (...)
   Checking uh-core v0.9.8 (...)
   Checking uh-daemon v0.9.8 (...)
   Checking uh-cli v0.9.8 (...)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 50s

$ cargo test -p uh-cli --lib
test result: ok. 108 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 27.28s

$ cargo test -p uh-cli --test acp_mode_e2e
running 21 tests
test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.44s

$ cargo test -p uh-tui --lib
test result: ok. 65 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.35s

$ cargo fmt --all --check
(no output, exit 0)
```

### E2E du chemin utilisé par mx (vrai binaire debug)

Script ajouté : `scripts/unharnessed-terminal-path-e2e.py` (faux fournisseur,
noyau Python réel, aucun réseau). Partie 1 : `--mode acp` avec `--session-dir`,
`--model faux-1` et `--append-system-prompt`, prompt complet dont le modèle
appelle l'outil `ipython` (`print(6 * 7)`) et reçoit `42` du noyau. Partie 2 :
lancement TUI avec une tâche, puis relance avec `--continue` et le **même**
`--session-dir` ; l'enregistrement des frames prouve un `session/load` et
l'absence de `session/new`.

```console
$ export TMPDIR=/home/lancelot/.cache/uh-tmp
$ python3 scripts/unharnessed-terminal-path-e2e.py /tmp/opencode/uh-terminal-path-e2e
PASS  acp: the real binary initializes over stdio
PASS  acp: the prompt calls the ipython tool with Python code
PASS  acp: the tool returns the kernel's output
PASS  acp: the full prompt streams its answer and ends the turn
PASS  acp: the session is written in the driver's --session-dir
PASS  acp: the agent exits cleanly
PASS  terminal: the launch's task is answered in the real TUI
PASS  terminal: Ctrl+Q leaves cleanly
PASS  terminal: --session-dir holds the conversation
PASS  terminal: --continue replays the conversation in the same --session-dir
PASS  terminal: it loads that session, it does not start a new one
PASS  terminal: the resumed TUI leaves cleanly

all passed
```

### Installateurs et tag de release

L'E2E de l'installateur est lancée avec le binaire debug (aucun build release)
pour vérifier le changement d'URL du tag, l'archive, les sommes et les
scénarios d'installation :

```console
$ UNHARNESSED_BIN=target/debug/unharnessed uv run scripts/unharnessed-install-e2e.py /tmp/opencode/uh-install-e2e
PASS  platforms: a version asked for is that release's archive, and its absence names the release
PASS  kernel: with uv, the install builds the Python kernel
PASS  kernel: the installed agent opens its terminal UI, runs a cell on the kernel's skills, and answers
PASS  uninstall: the versions and the link are removed
...
1 failed
```

L'unique échec est **préexistant et sans rapport** : le test s'attend encore à
« no terminal build for Windows yet » alors que `install.sh` répond depuis
déjà « on Windows, install with install.ps1 in PowerShell: … ». Les deux
versions du fichier sur `HEAD~1` le confirment ; conformément aux règles du
dépôt, ce test n'a pas été modifié pour masquer un échec. De même,
`UNHARNESSED_E2E_ONLY=turn python3 scripts/unharnessed-chat-e2e.py …` échoue
déjà sur la base sur un `turnStart` qui contient désormais `rewindTo` (1
échec sur 9 checks, le cell `ipython` et sa sortie passent). Aucune de ces
deux assertions n'a été touchée.

## Livrable

- 74 fichiers `vscode/` + 2 fichiers `.vscode/` supprimés, `.cursor/` conservé.
- Workflow `extension-release.yml` → `terminal-release.yml`, terminal-only ;
  version et tag lus dans `Cargo.toml`.
- Références IDE nettoyées dans README, scripts, commentaires et E2E.
- Restes justifiés : en-têtes Copilot et catalogue MCP « Marketplace ».
- Tests : 108 + 21 + 65 passés, fmt propre, E2E mx 12/12, install E2E
  conforme sauf une assertion préexistante sur le message Windows.
- Commit : `747991349` (non poussé).
