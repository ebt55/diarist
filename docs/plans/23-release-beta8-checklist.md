# 0.1.0-beta.8 release checklist

Status: prepared 28 Dec 2026. Not built, not published. Hand-built as in `docs/DEV.md` ("Desktop app (Tauri)"), like 0.1.0-beta.7 ([plan 21](21-release-beta7-checklist.md)); what is the same there is only named here. It needs no models release. **It has a database change** (migration 0006, schema 5 to 6), the first since 0.1.0-beta.5.

## 1. What is in it

| Pull request | What it brings |
|---|---|
| [#32](https://github.com/ebt55/diarist/pull/32) | Live recording on Vulkan keeps its words (ASR batching off there); missing live text is noticed; Stop does not wait for a dead server or a locked database |
| [#33](https://github.com/ebt55/diarist/pull/33) | A failed Stop is finished without a restart; recovery uses a model for each meeting's language |
| Text editing (this branch) | Correct, move, split and join lines; undo, restore, Review; corrections, names and merges stay with Process again ([plan 22](22-beta8-editing-schema.md)); a finished transcript is final whatever fails after it |

## 2. Tests on the final commit

All on one commit; a change after them starts them again.

- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`; in `apps/desktop`: `bun run check`, `bun run test`, `bun run test:screen`, `bun run build`. The pull request's check on `windows-latest` is green.
- [ ] The upgrade of a copy of a real data folder from schema 5: every old column the same, integrity clean, 0.1.0-beta.7 opens `diarist.db.bak-5`. Exports in six formats compared with 0.1.0-beta.7's.
- [ ] Files: the evaluation set gives the words, times and speakers of 0.1.0-beta.7, at the same speed.
- [ ] Live, through the real server, CUDA and Vulkan, both speech models: 60 s runs with known speech on both channels, 30-minute runs, the check for missing text on a healthy recording.
- [ ] `engine_gpu`, `acceptance_gpu`, the punctuation model's tests.

## 3. In the built app, on a data folder of its own

`DIARIST_DATA_DIR` points to a scratch folder; the installed app is closed and its folder is never opened.

- [ ] First start on a copy of a schema 5 database with old moves and splits: the meetings are there, `diarist.db.bak-5` is made, About says 0.1.0-beta.8.
- [ ] A database that cannot be opened: a message says why, and nothing is changed.
- [ ] E, Move, Split, Join, Ctrl+Z, Restore original text, Review, search and an export of a corrected meeting, with the keyboard and with the mouse.
- [ ] Process again on a corrected meeting: names, merges and corrections are there, or wait under Review.
- [ ] Record with a video playing, Stop: live words on both channels, the final transcript, playback. The global shortcut with the window hidden.
- [ ] Missing text: its message and Dismiss. A Stop that fails: Finish now. The Windows notification with the window hidden.
- [ ] The way back: the steps of docs/INSTALL.md, section 6, with 0.1.0-beta.7 on the scratch folder.

## 4. Before building

- [ ] `RELEASED_SCHEMA` is 6 (`crates/core/src/store/sqlite/mod.rs`, with its tests).
- [ ] Version `0.1.0-beta.8` in `Cargo.toml`, `Cargo.lock`, `apps/desktop/src-tauri/tauri.conf.json`, `apps/desktop/package.json`, README.md, docs/INSTALL.md, docs/DEV.md, docs/SETUP-WITH-AN-AGENT.md. `diarist-cli --version` prints it.
- [ ] CHANGELOG and the status line of docs/KNOWN-ISSUES.md carry the publishing day.
- [ ] The privacy scan over every line since the last pushed commit, before each push (plan 21, section 9).
- [ ] The pull request is merged into `main`, and the build runs from that commit with a clean tree.

## 5. Build, symbols, draft

As in plan 21, sections 5 and 6, with the new version.

- [ ] Installer, `.sig`, `diarist.exe`, `diarist.pdb`; SHA-256 and size of the installer.
- [ ] The built exe starts on an empty scratch folder.
- [ ] The symbols zip resolves an address and is kept locally.
- [ ] The notes: the CHANGELOG section, the line on code signing, SHA-256 and size, and that this version changes the database, with the way back.
- [ ] `gh release create v0.1.0-beta.8 --draft --prerelease --target main ...`; the assets have the local sizes.

## 6. Publish, then the updater

As in plan 21, section 7. Only then does an installed copy hear of it.

- [ ] Publish; the installer answers publicly with the local size.
- [ ] `updater/latest.json` from the `.sig`, in a pull request of its own; merged; the raw file shows the version.
- [ ] The update of an installed 0.1.0-beta.7, by its owner, with a copy of the data folder made before: download, signature check, restart as 0.1.0-beta.8, the same meetings, `diarist.db.bak-5` beside the database.
- [ ] If it fails: revert the manifest on `main` at once; the published release stays.
- [ ] The outcome goes into the updater row of docs/KNOWN-ISSUES.md.
