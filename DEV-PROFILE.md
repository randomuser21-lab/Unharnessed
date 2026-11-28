# DEV-PROFILE — trace rejouable

Base : `40b5eb1f7` (`Release binaries ship without debug data and optimize for runtime speed`).
Worktree : `/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile`.
Objet : accélérer le dev/test sans toucher `[profile.release]` (profil livré : `opt-level = 3`,
`lto = "fat"`, `codegen-units = 1`, `debug = false`, `strip = "symbols"`, laissé intact).

## Choix

- `[profile.dev]` / `[profile.test]` explicites dans `Cargo.toml` : `opt-level = 0`,
  `codegen-units = 16`, `incremental = true`, `debug = 0`.
- `[profile.dev.package."*"]` / `[profile.test.package."*"]` `debug = 0` pour ne pas grossir
  `target/debug/deps`.
- **`debug = 0` retenu plutôt que `"line-tables-only"`** : l'objectif est la vitesse
  d'itération sur SD card (moins de DWARF à écrire et à linker). Les backtraces de dev
  gardent les noms de fonctions (pas de `strip = "symbols"` en dev, seulement
  `-C strip=debuginfo`), et perdent seulement `file:line`. Or les échecs de test sont
  déjà identifiés par le nom du test et par le message de panic : `assert!` /
  `assert_eq!` portent `file:line` via `#[track_caller]`, indépendamment du debuginfo.
  Les tables de lignes n'apportent donc rien ici, et `debug = 1` de la config globale
  est en fait le niveau « limited » (plus lourd que `line-tables-only`).

## Hiérarchie de configuration (constat empirique, corrigé)

La consigne supposait qu'un `[profile.*]` du repo écrase `~/.cargo/config.toml`.
C'est l'inverse : la doc Cargo (« Specifying a profile in a config file or environment
variable will override the settings from `Cargo.toml` ») et l'observation confirment
que `~/.cargo/config.toml` gagne. Sur cette machine il impose `dev/test debug = 1`,
`incremental = true`, `rustflags = target-cpu=native + mold`, `sccache`, `jobs = 4` ;
`package."*"` y est à `debug = 0`, mais `*` **exclut les workspace members**.

Précedence des overrides (doc Cargo) : `package.name` > `package."*"` >
`build-override` > `[profile.X]` > défauts. Les entrées nommées ajoutées ci-dessous
ont donc bien la priorité sur `debug = 1` du profil global pour les 8 crates du workspace,
sans modifier la config machine ni le profil release.

### Preuve avant ajout des overrides nommés

```
$ cargo check -p uh-types -v 2>&1 | tail -30
...
     Running `sccache .../rustc --crate-name tokio ... -C embed-bitcode=no -C codegen-units=16 -C strip=debuginfo ...`
     Running `sccache .../rustc --crate-name uh_types --edition=2021 crates/uh-types/src/lib.rs ... -C embed-bitcode=no -C codegen-units=16 -C debuginfo=1 ... -C incremental=.../target/debug/incremental ...`
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 25s
```

`uh_types` (workspace member) avait `-C debuginfo=1` malgré `debug = 0` dans `Cargo.toml`.

### Preuve après ajout de `[profile.dev.package.uh-types] debug = 0`

```
$ touch crates/uh-types/src/lib.rs && cargo check -p uh-types -v 2>&1 | grep -E 'crate-name uh_types|Finished|error' | tail -5
...
     Running `sccache .../rustc --crate-name uh_types --edition=2021 crates/uh-types/src/lib.rs ... -C embed-bitcode=no -C codegen-units=16 ... -C incremental=.../target/debug/incremental -C strip=debuginfo ...`
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 15.92s
```

Plus de `-C debuginfo=1` : `-C strip=debuginfo` confirme `debug = 0` effectif.
(Le résumé Cargo « [unoptimized + debuginfo] » reflète le réglage global du profil,
pas les flags réels des crates.) Le `touch` n'a changé que le mtime, pas le contenu.

## Diff exact de `Cargo.toml`

```diff
diff --git a/Cargo.toml b/Cargo.toml
index bcab88a4c..b147ef1c9 100644
--- a/Cargo.toml
+++ b/Cargo.toml
@@ -108,6 +108,90 @@ unnecessary_literal_bound = "warn"
 unnecessary_semicolon = "warn"
 used_underscore_binding = "warn"
 
+# Development posture: fast iteration, portable across machines. opt-level 0
+# and 16 codegen units avoid optimization work and spread codegen; incremental
+# reuses unchanged crates; debug 0 avoids writing DWARF into target/debug/deps.
+# assert!/assert_eq! panic messages still carry file:line via #[track_caller],
+# and test names identify failures; dev binaries keep their symbol table, so
+# backtraces still show function names, just not file:line.
+# Contrast with the shipping profile below: release keeps maximum runtime
+# optimization and zero debug data; dev speed never leaks into it.
+#
+# Cargo precedence note: a [profile.*] in ~/.cargo/config.toml overrides the
+# manifest profile, and this machine sets dev/test debug = 1 ("limited").
+# Named package overrides rank above the profile-level value, and `*`
+# deliberately excludes workspace members, so the per-crate entries below
+# restore debug = 0 for our own crates here too.
+[profile.dev]
+opt-level = 0
+codegen-units = 16
+incremental = true
+debug = 0
+
+# Dependencies dominate target/debug/deps: never add debug info for them.
+[profile.dev.package."*"]
+debug = 0
+
+# Workspace members are not covered by `*`, so list them explicitly.
+[profile.dev.package.uh-types]
+debug = 0
+
+[profile.dev.package.uh-ai]
+debug = 0
+
+[profile.dev.package.uh-models]
+debug = 0
+
+[profile.dev.package.uh-agent]
+debug = 0
+
+[profile.dev.package.uh-core]
+debug = 0
+
+[profile.dev.package.uh-daemon]
+debug = 0
+
+[profile.dev.package.uh-tui]
+debug = 0
+
+[profile.dev.package.uh-cli]
+debug = 0
+
+# `test` inherits from `dev`; restated explicitly so test binaries follow the
+# same fast, debug-free dev posture on every machine.
+[profile.test]
+opt-level = 0
+codegen-units = 16
+incremental = true
+debug = 0
+
+[profile.test.package."*"]
+debug = 0
+
+[profile.test.package.uh-types]
+debug = 0
+
+[profile.test.package.uh-ai]
+debug = 0
+
+[profile.test.package.uh-models]
+debug = 0
+
+[profile.test.package.uh-agent]
+debug = 0
+
+[profile.test.package.uh-core]
+debug = 0
+
+[profile.test.package.uh-daemon]
+debug = 0
+
+[profile.test.package.uh-tui]
+debug = 0
+
+[profile.test.package.uh-cli]
+debug = 0
+
 # Shipping posture: maximum runtime performance, zero debug data.
 # `debug = false` emits no DWARF at all and `strip = "symbols"` removes the
 # symbol table at link time, so every release binary (Linux, macOS, Windows)
```

## Vérification

Toutes les commandes sont lancées depuis le worktree, avec le `cargo` du PATH
(`/home/lancelot/.cargo/bin/cargo`, toolchain 1.98.1 épinglée), une à la fois.
Aucun build `release` / `dist` n'a été lancé.

```
$ cargo check -p uh-cli 2>&1 | tail -25
    Checking crossterm v0.29.0
    Checking bit-set v0.8.0
    Checking xattr v1.6.1
    Checking filetime v0.2.29
    Checking line-clipping v0.3.8
   Compiling pulldown-cmark v0.13.6
    Checking tinyvec v1.13.3
    Checking ratatui-widgets v0.3.2
    Checking serde_yaml v0.9.34+deprecated
    Checking uh-ai v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-ai)
    Checking unicode-normalization v0.1.25
    Checking tar v0.4.46
    Checking uuid v1.26.1
    Checking ratatui-crossterm v0.1.2
    Checking fancy-regex v0.14.0
    Checking uh-agent v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-agent)
    Checking unicase v2.10.0
    Checking ratatui v0.30.2
    Checking uh-tui v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-tui)
    Checking uh-models v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-models)
    Checking uh-core v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-core)
    Checking uh-daemon v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-daemon)
    Checking uh-cli v0.9.8 (/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/crates/uh-cli)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 7m 54s
cargo_exit=0
```

Premier passage de test : échec **environnemental**, pas lié au profil. `/tmp` est un
zram de 7,6 Gio saturé par les homes E2E ; `tempfile` y écrit et les tests échouent
en `StorageFull`. La commande suivante a aussi perdu son log `tee` faute de place :

```
$ cargo test -p uh-cli --lib 2>&1 | tee /tmp/opencode/dev-profile-logs/test-uh-cli-lib.log | tail -30
tee: /tmp/opencode/dev-profile-logs/test-uh-cli-lib.log: No space left on device
...
test result: FAILED. 45 passed; 64 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.09s
error: test failed, to rerun pass `-p uh-cli --lib`
cargo_exit=101
```

Un `TMPDIR` placé **dans le worktree** a ensuite cassé quatre tests de snapshot
(`staging directory ... lies inside the snapshotted worktree`), vérifié sur un test isolé
qui passait sinon. `TMPDIR` doit être hors worktree, conformément à l'environnement
fourni :

```
$ TMPDIR=/home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/.tmp-test cargo test -p uh-core --lib 2>&1 | tail -10
staging directory /home/lancelot/.local/share/opencode/worktree/b2142c/dev-profile/.tmp-test/.tmpnfL8v8 lies inside the snapshotted worktree
...
    autonomous::gates::tests::shell_runner_runs_gates_and_snapshots
    resources::tests::context_files_global_then_ancestors_root_first
    resources::tests::resources_load_end_to_end
    workspace_snapshot::tests::snapshot_requires_a_git_worktree
test result: FAILED. 719 passed; 4 failed; 3 ignored; 0 measured; 0 filtered out; finished in 39.70s
cargo_exit=101
```

Résultats finaux (les seuls à retenir) :

```
$ TMPDIR=/home/lancelot/.cache/uh-tmp cargo test -p uh-cli --lib 2>&1 | tail -8
test subscription_login::tests::the_xai_login_stores_the_credential_and_reports_the_ts_status ... ok
test print_session_command::tests::goal_clear_answers_the_action_it_took ... ok
test print_goal::tests::threshold_hold_mints_before_the_compaction_and_runs_after ... ok
test print_goal::tests::goal_start_admits_the_continuation ... ok
test print_session_command::tests::goal_status_stream_matches_ts ... ok

test result: ok. 109 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 55.92s
cargo_exit=0

$ TMPDIR=/home/lancelot/.cache/uh-tmp cargo test -p uh-core --lib 2>&1 | tail -10
test workspace_snapshot::tests::verification_rejects_a_non_regular_file_manifest ... ok
test workspace_snapshot::tests::snapshot_never_reads_behind_symlinked_ancestors ... ok
test workspace_snapshot::tests::staging_and_staged_files_are_owner_private ... ok
test workspace_snapshot::tests::untracked_special_paths_never_block_the_leaf_open ... ok
test workspace_snapshot::tests::snapshot_drains_status_output_beyond_pipe_capacity ... ok
test workspace_snapshot::tests::verification_rejects_bad_manifests ... ok

test result: ok. 723 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 48.31s
cargo_exit=0
```

Aucun test existant n'a été modifié ; aucun test unitaire nouveau n'a été écrit.
Les répertoires temporaires créés pour ces vérifications ont été supprimés
(`.tmp-test` du worktree et `.tmp*` de `/home/lancelot/.cache/uh-tmp`).
