# Klobuk — the autonomous software factory

Turn an idea into issues, hand each issue to a Claude Code worker in its own git worktree, verify
the result independently and merge it. One binary, one SQLite file per repository, no server.

`klobuk` is a local software factory written in Rust. It keeps an issue store in your repository,
plans work with a pluggable methodology, dispatches Claude Code workers through
[Herdr](https://herdr.dev) (a terminal multiplexer for coding agents), checks their work with the
gates you configure and merges it through a local fast-forward queue or GitHub pull requests.
The language of the project you build does not matter: only the gates and the file scopes in the
configuration are project-specific.

![The Now view of the klobuk terminal UI: one question from a worker waiting for the human, two running workers with their cost against budget, and the issues that come next.](/assets/screenshots/now.svg)

![The Board view as a kanban with a column per status (backlog, ready, in-progress, blocked, validating, done) and a banner above it that names the question waiting for an answer.](/assets/screenshots/board.svg)

![The Queue view: one branch in the gates of the merge queue with every step of its attempt listed (rebase, the fmt, clippy and test gates, review, merge), and one branch merged today.](/assets/screenshots/queue.svg)

The pictures are drawn by the TUI's own renderer from demo data (a made-up notes tool), not from a
real project.

<a href="https://klobuk.michalsk.pl/media/klobuk_promo_en.mp4"><img src="https://klobuk.michalsk.pl/media/klobuk_promo_en.jpg" width="480" alt="Poster of the klobuk promo film; select it to watch the film with English subtitles."></a>

Watch the promo film, under two minutes: [English subtitles](https://klobuk.michalsk.pl/media/klobuk_promo_en.mp4)
([Polish](https://klobuk.michalsk.pl/media/klobuk_promo_pl.mp4)). Project site: [klobuk.michalsk.pl](https://klobuk.michalsk.pl/).

**Not a programmer?** The [user guide](https://github.com/numikel/klobuk/blob/main/docs/USER_GUIDE.md)
goes step by step from an idea to a working game.

## Why Klobuk

A *kłobuk* is a household spirit from the folklore of Warmia and Masuria, usually seen as a black
hen or rooster. It lives in the homestead, brings goods to it and works for the household as long as
it is looked after. The factory works the same way: it works for the owner of the repository as long
as it is fed with tasks and a budget.

## Choose your path

| What you need | Path | Outcome |
| --- | --- | --- |
| Turn a brainstorm into a backlog | [Plan from an idea](#2-plan-the-work) with `klobuk plan new` | An epic and small, scoped issues with acceptance criteria |
| Use a plan you already wrote | [Import a task list](#import-a-task-list) with `klobuk plan import` | The same issues, from a superpowers-style or spec-kit `tasks.md` |
| Let agents implement the backlog | [Run the factory](#4-start-the-factory) with `klobuk serve --dispatch` | Workers in worktrees, verified and merged without you typing `git` |
| Keep GitHub Issues and PRs in the loop | [GitHub integration](#github-integration) | Mirrored issues, pull requests merged after checks pass |

These are independent entry points. You can create issues by hand with `klobuk issue create` and
never run a planner, or plan with `klobuk` and merge by hand.

## Get started

You need:

- git 2.40 or newer.
- [Claude Code](https://docs.claude.com/en/docs/claude-code) on `PATH` (`claude --version`).
- [Herdr](https://herdr.dev) 0.9.5 (protocol 22) with its server running (`herdr status`). Workers
  are Herdr workspaces, so you can watch and talk to them.
- Optional: the [GitHub CLI](https://cli.github.com) (`gh`) when you merge through pull requests.

#### Download the program

No Rust and no Visual Studio C++ tools needed. Each
[GitHub release](https://github.com/numikel/klobuk/releases/latest) has these files, `<version>`
being a number such as `1.2.3`:

| System | File |
| --- | --- |
| Windows x64 | `klobuk-v<version>-x86_64-pc-windows-msvc.zip` |
| Linux x64, glibc 2.35 or newer (for example Ubuntu 22.04) | `klobuk-v<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Both | `SHA256SUMS`, the SHA-256 sum of each archive |

On an older Linux (`ldd --version` shows the glibc version) use [cargo](#install-with-cargo).
If the latest release does not list them (it was made before klobuk shipped archives), install with
[cargo](#install-with-cargo).

1. Download your archive and `SHA256SUMS` into the same folder.
2. Compare the sum. On Windows, in PowerShell, run `Get-FileHash` on the archive and check that the
   value equals the one on that file's line of `SHA256SUMS` (upper or lower case does not matter):

   ```powershell
   Get-FileHash .\klobuk-v<version>-x86_64-pc-windows-msvc.zip -Algorithm SHA256
   Get-Content .\SHA256SUMS
   ```

   On Linux, this must print `OK` for the archive:

   ```bash
   sha256sum --check --ignore-missing SHA256SUMS
   ```

   If the sum differs, delete the archive and download it again.
3. Unpack it into a folder of its own that stays, for example `C:\Tools\klobuk` (Explorer: **Extract
   All**) or `~/.local/opt/klobuk` (`mkdir -p` it, then `tar -xzf <archive> -C` it).
4. Add that folder to `PATH`. On Windows: search the Start menu for "Edit environment variables for
   your account", select `Path`, **Edit**, **New**, and enter the folder. On Linux, add
   `export PATH="$HOME/.local/opt/klobuk:$PATH"` to `~/.profile`, then sign in again.
5. Open a new terminal and check:

   ```bash
   klobuk --version
   ```

The programs are not code signed, so Windows may warn that the publisher is unknown ("Windows
protected your PC"). After the sum matched, select **More info**, then **Run anyway**.

To update, unpack the newer archive over the old one while no klobuk process is running.

#### Install with cargo

This builds klobuk on your computer. It needs Rust 1.89 or newer (`cargo`) and, on Windows, the
Visual Studio C++ tools:

```bash
cargo install klobuk
klobuk --version
```

Or install the development version from a clone of this repository:

```bash
git clone https://github.com/numikel/klobuk
cd klobuk
cargo install --path crates/klobuk
klobuk --version
```

#### Set up your repository

However you installed it, inside the repository you want to build (not this one):

```bash
cd ~/code/my-project
klobuk repo init --prefix mp      # creates .factory/config.toml and .factory/factory.db
klobuk repo doctor                # git, config, database, herdr, claude, gate programs, github
```

`repo init` also appends the runtime paths (`.factory/factory.db*`, `.factory/runs/`,
`.factory/plan/`, `.worktrees/`, `CLAUDE.local.md`, `.claude/settings.local.json`) to `.gitignore`
and `.git/info/exclude`; `repo doctor` warns when any of them is missing. `.factory/config.toml`
and `.factory/issues.jsonl` are meant to be committed.

### What the export keeps out of git

`.factory/issues.jsonl` is public the moment you push it, so every export (`klobuk export` and the
automatic one after a write) rewrites a path under a home directory: the account name goes, the rest
stays readable (`C:\Users\anna\src\a.rs` becomes `~\src\a.rs`). That covers the current user's home
(from `USERPROFILE` and `HOME`), `X:\Users\<name>` with either slash on any drive, `/home/<name>`,
`/Users/<name>`, the Git Bash and WSL forms (`/c/Users/<name>`) and the 8.3 short name (`RUNNER~1`)
in the title, body, acceptance criteria, file scope, labels, comments and the issue source (the
absolute path `plan import <file>` records). Other paths are left alone. The store keeps the text as
written, so the TUI and `issue show` still show full paths.

Redaction is one-way: importing a redacted export does not bring the original paths back, and a
redacted source (`~/plans/x.md#task-1`) no longer matches the absolute path of a later `plan import`
of the same file.

An explicit `klobuk export` also checks the same fields for e-mail addresses and secret-like strings
(well-known key prefixes, a PEM private-key header, `token=`, `password=` or `api_key=` followed by a
long value). It prints one warning per record, field and kind, for example
`warning: asf-203 comment 4 body: api-key`, and never the value; `--json` carries the same list in
`result.warnings`. Addresses on `users.noreply.github.com` and `example.com`/`example.org` do not
warn, and neither does an address or domain on your private allow list (below). Warnings leave the
exit code at 0; `klobuk export --strict` exits 1 when there is at least one (the file is still
written, and the message lists them), so a script can stop before the commit. In Git Bash, bash and
zsh:

```
klobuk export --strict && git add .factory/issues.jsonl
```

Windows PowerShell 5.1 has no `&&` (`The token '&&' is not a valid statement separator`); there,
test the exit code yourself (PowerShell 7 accepts both forms):

```powershell
klobuk export --strict; if ($LASTEXITCODE -eq 0) { git add .factory/issues.jsonl }
```

The automatic export redacts (home paths and watched words) but never warns and never fails because
of a finding. Secret-like strings and addresses are only reported, not removed: fix the comment or
the issue in the store, then export again.

#### Words only you know to hide: the private watch list

A surname, a client or a project name is private for one person, so the list of such words cannot
live in the repository. Put it in one TOML file in your user configuration directory, outside every
repository and shared by all your projects:

| System | Location |
|---|---|
| Windows | `%APPDATA%\klobuk\private.toml` |
| Linux | `$XDG_CONFIG_HOME/klobuk/private.toml`, else `~/.config/klobuk/private.toml` |
| macOS | `~/Library/Application Support/klobuk/private.toml` |

The environment variable `KLOBUK_PRIVATE_FILE` replaces the whole path (the tests use only this).
The file has two lists, both optional (the words and addresses here are invented):

```toml
# Words to hide from every export.
watch = ["zedwick", "quillan"]

# E-mail addresses or whole domains that must not warn.
allow_emails = ["me@corp.example", "team.example"]
```

- A missing file is not an error and changes nothing. A file that exists but cannot be read or
  parsed (also an unknown key, so a typo does not switch a list off silently) stops `klobuk export`
  and the automatic export; the error names the file and the line, never an entry.
- A watched word is matched as a whole word, with Unicode letters: `zedwick` hides `Zedwick,` and
  `ZEDWICK`, but not `zedwicks`, `zedwick2` or the domain `zedwickfarm.example`. Matching ignores
  case and Unicode form (precomposed or decomposed letters), here and in `allow_emails`; a spelling
  without the diacritic is a different word and needs its own entry.
  A letter, digit or combining mark next to the word makes it another word; `_`, `-` and `.` do not.
  An entry may hold several words (`anna maria`); blank entries are ignored.
- The account name of the current user (the environment variables `USERNAME`, `USER` and `LOGNAME`)
  is watched automatically, without any file. A name shorter than three characters is not watched
  automatically, because it would hit ordinary words; list it in the file if you want it hidden.
- In every exported text field (the same ones as the path redaction) each watched word becomes the
  same marker, `[redacted]`, so the export reveals neither which word was hit nor how long it was.
  This is one-way, like the path redaction: the store keeps the original text, but an export that is
  imported again does not bring the word back.
- An explicit `klobuk export` adds one warning per record, field and kind, with the kind
  `watched-word`, and never the word; `--strict` exits 1 on it like on the other kinds.
- An entry in `allow_emails` with an `@` is one exact address, one without is that whole domain
  (not its subdomains). The built-in exceptions stay.
- `klobuk repo doctor` reports whether a private file is in use: its path and how many entries each
  list holds, never an entry, and whether the account name is watched. If the file lies inside a
  git work tree, `doctor` and `klobuk export` warn that a private list must not be kept in a
  repository.

Two exports of the same store are identical apart from the `exported_at` time on the first line.

### Platforms

Windows is the system Klobuk is developed and used on every day. On Linux the test suite passes,
but no live factory run (Herdr plus Claude Code workers) has been done there yet. macOS is
untested. Reports from Linux and macOS users are welcome.

## The loop, step by step

Every command accepts `--repo <path>` (default: the current directory, any path inside the
repository works) and `--json` for a machine-readable envelope
(`{"ok":true,"result":…}` / `{"ok":false,"error":{"code","message"}}`). Exit codes: 0 ok,
1 error, 2 usage, 3 conflict (for example "already claimed").

### 1. Configure the repository

Open `.factory/config.toml`. The three settings that matter most:

```toml
[scheduler]
max_parallel = 2                          # workers running at the same time
max_waiting = 3                           # no new worker starts while this many wait for you
hotspots = ["Cargo.toml", "Cargo.lock"]   # files never edited by two workers at once

[worker]
model = "sonnet"
budget_usd = 5.0                          # per issue; the worker is stopped when exceeded
allowed_tools = ["Read", "Edit", "Write", "Glob", "Grep", "Bash(git *)", "Bash(klobuk *)", "Bash(cargo test *)"]

[[gate]]
name = "test"
cmd = ["cargo", "test", "--workspace"]
timeout_s = 900
```

Gates are the commands that must pass before anything is merged: formatter, linter, tests, a
build. Put the same commands your CI runs. The full annotated template is in
[Configuration](#configuration).

#### Gates that run only for some files

In a repository with two parts, the tests of one part need not run for a change in the other. `paths`
lists the files a gate is about, as the globs of a `file_scope`. A repository with a Python backend in
`api/` and a React frontend in `web/`:

```toml
[merge]
verify_main_after = true          # run every gate on the default branch after each merge

[[gate]]
name = "api-lint"
cmd = ["python", "-m", "ruff", "check", "api"]
paths = ["api/**"]

[[gate]]
name = "api-test"
cmd = ["python", "-m", "pytest", "api"]
paths = ["api/**"]

[[gate]]
name = "web-install"              # a worktree starts without node_modules
cmd = ["npm.cmd", "--prefix", "web", "ci"]        # "npm" on Linux and macOS
paths = ["web/**", "api/schemas/**"]

[[gate]]
name = "web-test"
cmd = ["npm.cmd", "--prefix", "web", "test"]
paths = ["web/**", "api/schemas/**"]
```

> **Warning:** when the backend changes data the frontend uses, name those files in both gates.
> Here `api/schemas/**` holds the shapes of the responses, so the web gates list it too. Without it,
> a branch that renames a field passes the backend tests, is merged, and breaks the frontend without
> a frontend test ever running.

- A gate without `paths` always runs.
- Verification and the merge queue run a gate with `paths` only when the branch changed a matching
  file (a moved file counts with its old and its new path). Otherwise the gate is skipped: the Queue
  view marks it `[-]` `skipped`, and the reviewer is told it did not run.
- The run on the default branch (`[merge] verify_main_after = true`) skips no gate for its `paths`; it
  runs the gates whose `when` includes `main`. Without it no step runs all the gates together.
- `klobuk repo doctor` warns about a pattern that matches no tracked file, about `paths` while
  `verify_main_after` is off and about a gate with `paths` whose `when` leaves out `main`.

### 2. Plan the work

Write the idea down as Markdown, then let the planner turn it into a PRD and issues:

```bash
klobuk plan new --from docs/ideas/search.md --dry-run   # look at .factory/plan/<slug>/ first
klobuk plan new --from docs/ideas/search.md             # creates the epic and its issues
klobuk issue list
klobuk issue show mp-3
```

The planner runs `claude -p` twice (idea → PRD, PRD → issues) with JSON schemas, using the model
and budget from `[planner]` (default `claude-haiku-5-5`, 5 USD per step). A step that reaches its
budget or its turn limit stops the plan with a message that names the limit and the command that
raises it (`klobuk config set planner.budget_usd 10`); steps that finished are kept under
`.factory/plan/<slug>/`. Each issue comes with a
title, a body, acceptance criteria, a `file_scope` (the globs the worker may edit) and
dependencies. Review them: a tight `file_scope` is what lets two workers run in parallel without
stepping on each other, and the scheduler refuses to run an issue with an empty scope next to
anything else.

A plan takes minutes, so `plan new` says on stderr when each step starts and ends
(``plan: step 1/2 `prd` started``). The progress never goes to stdout. `--quiet` turns it off, and
also the human summary, as before; the `--json` output is the same with or without it. The steps are those of the active methodology. A second terminal shows them in
`klobuk tui`: the Now view lists every running plan under PLANNING, step by step, marked `[x]`
done, `[ ]` running or waiting and `[!]` failed, with time and cost. A plan that failed, or whose
process ended (Ctrl+C, a closed window), stays there with the reason and the command that helps
until a newer plan starts, 24 hours at most. The Log view keeps every step. A plan is neither an
issue nor an epic, so the Board does not show it; its last event belongs to the epic it made.
These events never hold the text of the idea.

When the PRD leaves questions open, `plan new` (also with `--dry-run`) ends with a note:
`note: the PRD has 3 open question(s), 1 blocking. Read <prd> and answer the blocking one(s) before
you start the loop.` `--json` carries `open_questions` and `blocking_questions`. The count expects the
form the `klobuk-default` prompt asks for: a `### Q1: …` heading and a `Blocks: yes` or `Blocks: no`
line. A question without a readable `Blocks:` line counts as blocking. A methodology you copied
earlier keeps its old prompt, so add that form there if you want the note.

`plan new` and `plan import` (both also with `--dry-run`) warn about what can be seen without a
model. A warning stops nothing: the issues and the exit code are the same. `--json` carries them in
`warnings`, each with `kind`, `tasks` and, for a pattern, `pattern`.

- `warning: task 2 has no acceptance criteria`
- ``warning: task 2: `src/x.rs` matches no tracked file and is not listed as new``
- `warning: tasks 1 and 3 share files and neither depends on the other`

A task names the files it creates in `new_files` (the `klobuk-default` prompt and schema ask for
it); an imported task list names them with the `Create:` and `Add:` labels of its `**Files:**`
block, and a `spec-kit` list has no such label, so each file it creates is warned about. A glob
listed as new covers the paths it matches. A methodology you copied earlier keeps its old schema, so
every new file is warned about until you add `new_files` to it. `plan import --dry-run` outside a
git repository does not check the patterns.

Fix what the planner got wrong:

```bash
klobuk issue edit mp-3 --scope "src/search/**" --scope "tests/search.rs"
klobuk issue dep add mp-4 mp-3
klobuk issue create --title "Add search index" --scope "src/index.rs" --accept "index builds in < 1 s" --dep mp-3
```

#### Import a task list

If you already have a plan, import it instead of generating one:

```bash
klobuk plan import docs/plans/2026-11-05-search.md --dry-run
klobuk plan import docs/plans/2026-11-05-search.md
klobuk plan import specs/001-search/tasks.md --format spec-kit
```

Two formats are understood. `md-tasks` is the shape produced by plan-writing skills such as
superpowers `writing-plans`: `### Task N: Title` headings, a `**Files:**` block, `- [ ]`
checkboxes as acceptance criteria, `[parallel]` to drop the implicit dependency on the previous
task and `**Depends on:** Task 1`. `spec-kit` reads `tasks.md` produced by GitHub spec-kit
(`- [ ] T001 [P] Description in path`). `--format auto` picks the right one.

### 3. Check what would run

```bash
klobuk issue ready        # backlog issues whose dependencies are all done become ready
klobuk run plan           # which ready issues start now, and why the rest wait
```

The allocation plan is deterministic: priority first, then the longest dependency chain, then id.
An issue waits when its dependencies are open (`deps_open`), when its scope overlaps a running
worker (`scope_conflict`), when it shares a hotspot, when too many workers wait for you
(`waiting_full`), when all slots are taken (`slots_full`) or when it has no scope at all
(`no_scope`).

**A worker that waits for you takes no slot.** Once its run is `blocked` on a BLOCKER or a question
to you, it no longer counts against `[scheduler] max_parallel`, so the next issue starts. It keeps
its claim, worktree and file scope: an issue with an overlapping scope still waits. So that waiting
workers do not pile up, no new worker starts while `[scheduler] max_waiting` of them (default 3, at
least 1) wait; `klobuk run plan`, the `UP NEXT` line of the TUI and your reminders say so. A worker
whose answer arrives goes on at once, also when the slots are full, so for a while more than
`max_parallel` may be working; nothing new starts until the number is below it again. A worker on a
permission prompt keeps its slot. Reviewers keep their own limit.

### 4. Start the factory

Open Herdr, then in any pane:

```bash
klobuk tui --serve                       # the TUI, and the loop in a Herdr workspace of its own
klobuk serve --dispatch --interval 30    # or the loop alone, in this pane
```

Every tick the orchestrator:

1. watches active workers (posts a BLOCKER when one waits for input, verifies finished work),
2. processes the merge queue (rebase → gates → fast-forward or pull request),
3. promotes issues whose dependencies are now done,
4. closes epics whose children are all done or cancelled,
5. with `--dispatch`, starts a worker for every slot of the allocation plan.

Without `--dispatch` the loop only watches and merges, and you start workers by hand:

```bash
klobuk run start mp-3
klobuk run start mp-3 --approve <inputs_hash>   # refuses if the plan changed since `klobuk run plan`
```

#### Starting and stopping the loop from the TUI

`klobuk tui --serve` makes sure a dispatching loop runs for this repository: it attaches to the one
that runs, or starts `klobuk serve --dispatch` in a new Herdr workspace labelled `klobuk loop: <repo>`.
The same start is the `S` key. The loop is not part of the TUI: quitting the TUI or closing its window
stops nothing, and the next `klobuk tui` shows the loop as it is.

| Key | What it does |
| --- | --- |
| `S` | Start the loop when none runs (never started, or stopped) |
| `X` | Stop the loop. It asks why (default `stopped from the TUI`), and first asks `y`/`n` while work is in flight, naming what is left waiting |
| `L` | Focus the loop's Herdr workspace, where its own output is (also after it stopped) |

From a shell or a script, `klobuk serve --stop [--reason "usage limit: 5-hour window at 85%"]` is the
same stop. It returns at once and exits 0, also when no loop runs. The loop finishes the step it is in:
it starts no further worker or gate run, waits for a gate run in flight and records its result, then
writes the reason and exits. Workers that are running keep running; the next loop verifies and merges
their work. The header and the `LOOP` line of the Now view show the reason, and where the loop runs
and in which mode (`dispatch` or `observe`).

The workspace stays after the loop ends, so you can read its output. Each start opens a new one; close
old ones in Herdr. When Herdr is not available the TUI says so and shows the command for a separate
terminal; klobuk never starts a hidden background process instead. It does not start Herdr either.

**One loop per repository.** A running loop holds a lock (`.factory/runs/serve.lock`) until its
process ends, so a second start is refused whoever made the first: the TUI, the flag or a plain
`klobuk serve`. The operating system drops the lock after a crash or a reboot, so the pulse left
behind is shown as stopped and the next start takes over at once. A loop started by klobuk 0.2.0 or
older holds no lock: its pulse counts as live until it is silent for a few minutes or its process is
gone, and it cannot be stopped with `--stop` (press Ctrl+C in its terminal).

`klobuk serve --once` runs a single tick, which is handy in scripts and tests. For an unattended
run use `klobuk serve --dispatch --until-done [--max-ticks N] [--exit-when-waiting]`: the loop stops
on its own and prints a summary with the reason `all_done` (exit 0), `max_ticks` (exit 0) or `stuck`
(exit 3). Errors exit 1, a wrong combination of flags 2.

A reviewer that could not start is work in progress: the loop goes on and a later tick starts another
one. After two failed starts in a row the merge item fails with a BLOCKER for you.

**Waiting for you is the default.** When nothing runs and nothing can start, the loop looks at why.
If something asks for you, it is *parked*: it stays alive, keeps ticking (reminders and
notifications go on) and picks the work up as soon as you answer, with no restart. These wait for you:

- a worker waiting for input (a permission prompt, an AskUserQuestion), and a stalled, over-budget
  or failed run;
- a pending [permission request](#permission-requests);
- an unanswered QUESTION to `human`;
- an issue in `blocked`;
- a failed or blocked merge item.

It is the list behind the [NEEDS YOU rows](#5-watch-and-answer) of the TUI, where a blocked issue has
no row of its own. The row of an approved branch parked because the main checkout has uncommitted
changes is shown only in the TUI: this list does not hold it, so no reminder or notification is sent
for it. While workers wait for you, each reminder
ends with how many, such as `(2 workers wait for you)`. When nothing asks for you, the loop is at a
true dead end and ends with `stuck` (exit 3): an open issue that depends on a cancelled issue (or on
a cycle), or a `ready` issue when the loop runs without `--dispatch`, because no answer can change
that.

A worker counts as **stalled** when it ended its turn without `klobuk issue finish`, with no question
to you and no BLOCKER open. A turn that ended to wait for the session's own background task or
scheduled wake-up does not count, as far as its `Stop` hook names one (a Claude Code that names none
is taken at its word), and neither does a worker that has not finished its first turn yet, or one that
waits for a turn to be sent again (API error, usage limit) or for your answer to reach it. Nothing is
closed: `a` answers it, and it is `working` again once it takes a turn. While a sent-back worker waits
for work of its own, its new commits are not queued for verification on its behalf either. A run is also stalled when
resending a turn after an API error or continuing after a usage limit did not get it going.

While it waits, the loop says so: it prints one notice (`serve is alive and waiting for you`) with
what it waits for, writes it to the pulse (`.factory/runs/serve.json`, field `waiting`), and the TUI
header reads `loop waiting for you: mp-3 question (+1)`. The summary lists the same under `waiting`.

Scripts that want the exit code instead of a patient loop pass `--exit-when-waiting`: the loop then
ends with `stuck` (exit 3) as soon as nothing runs or can start, whether or not something waits for
you, and the summary names what it was. `--max-ticks N` ends the loop in both modes with `max_ticks`
(exit 0).

#### The output of the loop

By default the loop prints text, and each line starts with the time (UTC, `2026-01-15T14:03:07Z`).

`klobuk serve --log-format json` prints one JSON object per line on stdout, for a log tool or a file:
`klobuk serve --dispatch --log-format json > loop.jsonl`. There are two sorts of lines:

- an **event** for everything that is written to the store, by the loop, a command, a hook or the
  TUI: `time`, `level` (`info`, `warn`, `error`), `kind`, `seq`, `issue` and `run` where it has
  them, and `fields`;
- a **message** of the loop: `time`, `level`, `message`, and `issue` and `run` where it has them.

```json
{"fields":{"attempt":1,"runtime":"herdr"},"issue":"mp-3","kind":"run.created","level":"info","run":"<run id>","seq":41,"time":"2026-01-15T14:03:07Z"}
{"level":"info","message":"klobuk serve: every 10s with dispatch (Ctrl+C to stop)","time":"2026-01-15T14:03:07Z"}
```

The event lines take the place of the tick reports. `fields` holds only what is listed for the kind of
the event: numbers, names from fixed sets or from the config, ids and commits. What somebody wrote,
paths and the output of commands stay in the store. A message is the text the loop would print, so
it can name a task's question or a file of yours.

The events start with those written after the first such start. `.factory/runs/log.cursor` holds the
last one that went out, so the next start goes on from there, with what was written while no loop ran.
Delete the file to start at the newest event again. A loop that is killed while it writes can repeat
one line. `klobuk serve --once` beside a running loop leaves the file alone, so its lines come again
from the loop, or from another such call. `--log-format json` cannot be combined with `--json`, and other commands print as before.

#### Telemetry over OTLP

With `[telemetry] enabled = true` (off by default), `klobuk serve` sends its logs, metrics and traces over
OpenTelemetry to a receiver you name in the environment; it needs klobuk 0.4.0 or newer. See
[Telemetry](https://github.com/numikel/klobuk/blob/main/docs/OPENTELEMETRY.md) for how to turn it on, what is
never sent and an example with a dashboard.

#### Keeping the computer awake

A Windows computer that goes to sleep stops the factory, on a laptop with Modern Standby also when the
screen turns off with the charger connected. With `[serve] keep_awake = true` (off by default;
`klobuk config set serve.keep_awake true` or the Config view, no restart) the loop asks Windows not to
sleep while an agent, a gate or a review works. The screen may turn off.

What the loop itself does next counts as work too, so sleep is not released between two ticks: a
queued merge, a review to start or a verdict to read, an answer to send, the tasks a merge just
unblocked and (with `--dispatch`) a task ready to start.

So does a [pause for the 5-hour usage window](#usage-limits) while something waits for its end: all of
the above, a worker or reviewer that the limit stopped or whose prompt is held, and a finished run
still to be verified. The factory then goes on after the reset by itself. A pause for the weekly window,
or one that `limits.after_reset = "wait"` leaves to you, lets the computer sleep unless an agent or a
gate still works, or the merge queue has a move that uses no account usage. A pull request that waits for its checks on GitHub does not keep it awake.

It lets go when the loop has no work or only waits for you, when it stops, and when it is killed. On
battery it holds nothing, so the computer sleeps as usual and does not run empty. It does not stop you
from putting the computer to sleep: the lid and the power button work as before. `klobuk serve --once`
holds nothing.

On Linux and macOS the setting does nothing. `klobuk repo doctor` says whether it is on. The loop uses
[`SetThreadExecutionState`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setthreadexecutionstate);
`powercfg /requests` in an elevated terminal lists what currently holds off sleep.

#### Waiting for the charger

On battery a laptop slows down, tests take several times longer and the computer can run empty in the
middle of an agent's turn. With `[serve] min_battery_percent = 30`
(`klobuk config set serve.min_battery_percent 30` or the Config view, no restart; `0`, the default, is
off) `klobuk serve` on battery below 30% starts no new agent, gate or review. What is under way is
finished: an agent that works keeps working and still gets answers and findings to fix, and a gate run
in flight is concluded. Nothing new is taken from the merge queue meanwhile; an item whose reviewer
approves it, or a pull request that is ready, is still merged, except with `merge.verify_main_after`:
each merge then needs a check of `main`, so merges wait too. When the charger is connected the loop goes
on by itself.

`serve` prints `waiting for the charger: battery at 23%, below serve.min_battery_percent = 30`, and the
TUI shows the same line under its header; the Now view adds `waiting for the charger` to the loop's line.
The wait is not a stop: the loop keeps watching its runs, and
`--until-done` does not end because of it. `--max-ticks` still ends the loop, except while a check of
`main` after a merge (`merge.verify_main_after`) is still to run. `klobuk serve --once` follows the
setting too.

It works on Windows only. A computer without a battery, or a battery level or power source the system
does not tell, stops nothing. On Linux and macOS the setting does nothing, and `klobuk repo doctor`
says so. The loop reads
[`GetSystemPowerStatus`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getsystempowerstatus).

#### Usage limits

On a claude.ai subscription the account has a 5-hour and a weekly usage window, and a loop left
alone can use both up. `klobuk serve` therefore keeps a reserve of each:

| Setting | Default | Meaning |
| --- | --- | --- |
| `limits.five_hour_reserve_pct` | `10` | Percent of the 5-hour window that stays unused (0 to 50; `0` turns this brake off) |
| `limits.weekly_reserve_pct` | `10` | The same for the weekly window |
| `limits.max_reading_age_minutes` | `5` | A reading older than this counts as unknown (at least 1) |
| `limits.probe_interval_minutes` | `5` | Without a current reading, ask `claude -p /usage` at most this often (`0` never asks) |
| `limits.after_reset` | `resume` | After the reset of a window the loop paused for: `resume` goes on by itself, `wait` stays paused until you start `klobuk serve` again |

When a window's use reaches 100 minus its reserve, the loop pauses. By default it goes on by itself
once that window resets, or once a newer reading shows that you reset the limits by hand. With
`limits.after_reset = "wait"` it stays paused past either until you
stop it (`klobuk serve --stop`, or `X` in the TUI) and start `klobuk serve` again; a single `klobuk serve --once` does not resume it.
The new loop asks for a fresh reading first (see below) when the stored one is older than
`limits.max_reading_age_minutes` and the last probe is `limits.probe_interval_minutes` ago. If you
reset the limits by hand and start it sooner, it pauses again on the old reading and then asks
nobody: stop it and start it once more after those times (5 minutes each by default).
During the pause it starts no worker or reviewer, sends no review findings,
gate failure or conflict back to a worker, and sends no turn again after an API error.
The merge queue goes on, because rebases, gates and merges use no account usage: an approved branch
merges, and a gate failure or a conflict found meanwhile is held and sent to its worker when the
pause ends. A new verification waits for the limits. Running sessions finish their turn. A session that stops on
`You've hit your session limit` or `You've hit your weekly limit` stays `working` and gets one short
continue message once the pause is over and the reset time its message named has passed. It does not
wait for that time when a reading shows that you reset the limits by hand: at least 10 points below
full, from a response or probe at least 60 seconds after `serve` saw the message. Where no such
reading comes (no session reports, and no probe brings one), send it on with
`klobuk run reply <id> "continue"`. `serve` says which kind of pause it is,
`paused for usage limits: 5-hour window 93% used, resumes at 19:10` or
`paused for usage limits until you resume (5-hour window 93% used)`, with the age of the reading;
the TUI shows the same on its second header line, `klobuk repo status` shows the latest reading, the
time left until each window resets and the reading's age, and you are notified once when the pause
starts and once when it ends. `--until-done` keeps waiting through a pause.

**Where the numbers come from.** Claude Code passes `rate_limits` to the
[status line command](https://code.claude.com/docs/en/statusline), which every worker and reviewer
runs as `klobuk hook status`. klobuk keeps the latest reading in `limits.json` next to the private
file (see [What the export keeps out of git](#what-the-export-keeps-out-of-git)), one file for all
repositories of your user. klobuk reads no credentials and calls no endpoint itself.

**When no session reports**, the reading ages out: between tasks, or while gates run for half an
hour. Before it starts a worker or a reviewer, sends findings back or prompts a worker again, and
while it is paused (not while `after_reset = "wait"` holds the pause), `klobuk serve` then asks Claude
Code itself: it runs `claude -p /usage`, without a shell, in
`--safe-mode`, and reads the two lines `Current session` and `Current week (all models)`. That makes
no model request and costs nothing. The answer is stored in `limits.json` like a reading of a
session, dated by the time of the probe. The probe runs at most once in
`limits.probe_interval_minutes`, never twice at a time (one `limits-probe.lock` for all your
repositories), and is stopped after 60 seconds.

> [!NOTE]
> Claude Code does not document `/usage` for `-p`, and its answer is prose. klobuk asks for the
> times in UTC and takes both lines or nothing. If the command, the flags or the wording change, the
> probe brings nothing and the limits are **unknown**, never guessed; the header and
> `klobuk repo status` say why the probe failed. Should an answer ever cost a model request, klobuk
> drops it and does not probe again for 24 hours. `claude` must be a program on `PATH` (the native
> installer's `claude.exe` on Windows; an npm `claude.cmd` needs a shell and is not run). The
> variable `KLOBUK_USAGE_PROBE` names another program to run instead, or `off`.

The factory's sessions set `refreshInterval` to 60 seconds, so Claude Code also runs the command
while a session only waits. What it passes then is what the session last received, and
`rate_limits` does not say when that was. klobuk therefore dates a reading by the session's latest
API response: it remembers `cost.total_api_duration_ms` ("Total time spent waiting for API
responses") per session, and a run in which that number has not changed does not make the reading
younger. Several sessions report into the same file, some of them with old numbers. Within one window
(the same `resets_at`) use normally only rises, so the highest value seen is kept until a later
`resets_at` starts the next window. The exception is a reset of the limits by hand, which lowers the
use and keeps `resets_at`: a value at least 10 points lower, from a response at least 60 seconds
newer, replaces the stored one. A response that is at least 60 seconds older than the stored one never
raises it, so the higher numbers that idle sessions keep repeating stay ignored, also when the use
climbs back towards them.

The TUI's second header line shows the latest percentages, the time left until each window resets and
the age of the newest response behind them and where it came from, a factory session or the probe,
for example
`limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% (resets in 6 d 08 h) · read 40 s ago (session)`
(on a narrow terminal the weekly countdown is shortened first). A reading older than
`max_reading_age_minutes` is unknown, with one exception: a window that was at its level keeps the
loop paused until it resets or a newer reading shows a reset by hand. Without a reading the line says
why. With no worker or reviewer turn in
progress (for example while gates run) nothing can report, so it reads
`limits: not measured, no session is running (last: 5-hour 33%, 6 min ago)`, followed by the probe's
failure when it had one. It reads `limits: unknown (…)` while a session should be reporting, and
names a session that stopped doing so.

- **The limits are shared** with everything else on the account, your own Claude sessions included.
- **The brake sees your other use only when it asks.** While factory sessions report, what you use
  elsewhere is seen with their next report; otherwise with the next probe.
- **Without a valid reading** (a fresh machine, every window past its reset, or an old reading
  below the level, and a probe that brought nothing) the loop starts at most one session at a time, whatever `max_parallel` says, until a session or a probe reports (a worker that waits for you still counts here). Claude Code
  sends no `rate_limits` to API-key users: set both reserves to `0` there, which turns the brake and
  this rule off.

Commands you run by hand (`klobuk run start`, `klobuk merge tick`, `klobuk run reply`) are not held
back.

### 5. Watch and answer

```bash
klobuk tui                 # board, agents, inbox, merge queue, event log (run it as a Herdr pane)
klobuk run list
klobuk run show mp-3       # run state, cost, tool calls, live agent state
klobuk issue inbox         # unread comments addressed to you (`human`) or to all
```

A worker that cannot go on without you (a tool is missing, you must grant access) posts a BLOCKER and
ends its turn. A run whose worker has ended its turn with an open BLOCKER or QUESTION to `human` is
`blocked` at once, as **waiting for you**: the run list, the TUI (Board, Agents, NEEDS YOU) and the loop
header show the first line of the comment, and the reply (`a` in the TUI, or
`klobuk run reply <id> "…"`) answers it and sends the worker on. An ANSWER posted with
`klobuk issue comment` is typed into its pane on the next tick. A worker still inside its turn is not
shown as waiting, unless klobuk holds its question (`questions = "klobuk"`): that run is shown as
waiting while its hook waits, `klobuk run reply` stores your text as the ANSWER to every question still
open and types nothing, and an ANSWER posted with `klobuk issue comment` is returned to the worker by
the hook. A run whose pane is gone, or whose idle session stopped reporting, fails with that
reason; its issue is `ready` again and a new start goes on from the kept branch.

After a restart of the computer Herdr reopens the panes and starts each session as
`claude --resume <id>`, without the factory's settings: no scope guard, budget check or record of
questions. `klobuk serve` (and `klobuk run watch`) sees that on the command line of the pane's process
and reopens the session itself: the same conversation, the settings and options of a fresh start, the
same worktree, run and attempt; cost and tool calls go on. A worker that was in the middle of its work
is told once to check `git status` and `git diff` and carry on
(one with a prompt still held for the usage limits gets that prompt instead). One that was waiting for you is told
nothing: its question stays open and you answer it as before. A reviewer is reopened the same way, and
so is a session before a reply or review findings are typed into it. Until then the TUI shows the
run as `restarted`. When the session cannot be reopened, the run fails with the reason and a new start
goes on from the branch; a run over its budget stays stopped and you get a BLOCKER instead.

A worker asks you with Claude Code's `AskUserQuestion` tool. `[worker] questions` says where the
question is answered:

- `"klobuk"` (the default): klobuk holds the question itself. No window is drawn in the pane and
  nothing is typed into it. The run shows as waiting for you, and the factory records each question
  as a QUESTION comment. In the TUI, `a` (Now, Inbox, Agents) opens it with its header and every
  option with its description (it opens at the start of the question; `PgUp`/`PgDn` scroll): `↑`/`↓` move, a digit or `Enter` picks, `Space` ticks where several
  options are allowed, `t` types an answer of your own, `Esc` closes without sending. The questions of
  one call are answered one after another and handed over together. From the shell, answer each with
  `klobuk issue comment mp-3 --type ANSWER --reply-to <n> --body "..."`. Picking the grant option of a
  `SCOPE:` request adds the paths to the issue's scope. **A question held this way cannot be answered
  from your phone through Remote Control of the worker's session.**
- `"dialog"`: Claude Code draws its own window in the worker's pane, which you can also answer from
  your phone through Remote Control. `a` in the TUI shows the pane: `↑`/`↓` move the highlight and the
  window stays open; a digit or `Enter` answers (on a one-question dialog and a permission prompt
  `y`/`n` are sent too); `t` types a reply; `Esc` closes without sending. Where the options have
  previews, only `Enter` on the highlighted option answers, so move with the arrows.

With `"klobuk"`, a worker waits `question_wait_minutes` (default 60; `0`: as long as it takes). After
that it is told to commit its work and end its turn; the questions stay open and klobuk types the
answers into the session once you give them, as long as the run is still going and its issue is in
progress. The setting is read at every question, so a change also
holds for sessions that already run.

#### Permission requests

When a worker or a reviewer wants to run something its allowed tools do not cover and Claude Code would
ask for permission, a `PermissionRequest` hook hands klobuk the tool and the exact input. The request
is stored and shows up as its own item, `permission request`, in the TUI, in the reminders and in
`klobuk run permit`. You have three answers:

| Answer | CLI | TUI key | Effect |
| --- | --- | --- | --- |
| Allow once | `klobuk run permit 7 once` | `y` | this one call runs |
| Allow for this run | `klobuk run permit 7 run` | `s` | this call and every identical one of the same run; gone when the run ends, also for a run later sent back for a fix |
| Deny | `klobuk run permit 7 deny "use the script"` | `n`, then the reason and `Enter` | the call does not run and the worker reads your sentence |

"Identical" means the same tool and the same input. For `Bash` the `description` field is left out of the
comparison, because Claude words it anew each time. A call covered by an earlier "for this run" answer is
allowed without asking and is still recorded.

`a` in the TUI opens the request with its whole input; long input scrolls, and `←`/`→` switch between
pending requests. Control characters and invisible characters are written out (`‹U+001B›`, `⏎` for a
line break). `klobuk run permit` without arguments lists the waiting requests. Only you or the
orchestrator can answer, from the repository outside its worktrees: the command is refused inside a worker, and the worker settings deny it.

The hook waits `permission_wait_minutes` (default 60; `0`: as long as it takes). The setting is read at
every request; the timeout written into the settings of a session is the one of the time it started.
With no answer in time, or a store that cannot be read, the hook gives **no decision** and Claude
Code's own prompt is used: the run becomes `blocked`, a BLOCKER comment with the last screen lines
lands in your inbox, and you answer in the pane or with `klobuk run keys`. Deny rules of the settings
are checked by Claude Code before the hook is asked, so no answer here gets past them.

A non-blocking question is a QUESTION comment addressed to
`human`; `klobuk issue finish` refuses until it has an ANSWER. From the shell:

```bash
klobuk run reply mp-3 "Use the existing Tokenizer; do not add a dependency."
klobuk run keys mp-3 Enter                     # submit the highlighted option of a dialog
klobuk issue scope add mp-3 src/other.rs       # grant a SCOPE: request and answer it in one go
klobuk issue comment mp-3 --type ANSWER --to mp-3 --reply-to 12 --body "Keep the alias."
klobuk run nudge mp-3      # remind the worker about the finish ritual
klobuk run abort mp-3      # stop the worker, release the claim, keep the worktree
```

TUI keys: `1`–`7` views (Now, Board, Agents, Inbox, Queue, Log, Config), `Tab`/`Shift+Tab` cycle,
`j`/`k` move, `g`/`G` jump, `Enter` details (`PageUp`/`PageDown` scroll them), `a` answer, `s` start the selected ready issue,
`m` enqueue for merge (in the Inbox: mark one issue read, `M` all), `f` focus the worker's pane,
`v` re-verify a failed run (on the Board: open a review of the selected task), `x` abort, `t` tick,
`S`/`X`/`L` start, stop and focus the loop, `?` every binding, `q` quit.

On the Board a review has no row or card of its own: it belongs to the task it reviews. The details
of the task list its review rounds under `Review rounds`, oldest first, each with the round, the
review issue, the result (`approve`, `changes`, `still running` or `no verdict`), the cost and the
duration. `v` opens the newest round full screen and, pressed again, the one before it; the action
keys (`a`, `f`, `r`, `x`, …) then act on the review, and `Esc` returns to the task. While a reviewer
runs, the row or card of the task reads `review r2` (in red when the reviewer waits for you). The
filter finds a task by the id of one of its reviews. A review whose task is cancelled or missing
keeps a row and a card, `(review of …)`.

The Now view is the
operator's desk: [NEEDS YOU](#needs-you-and-the-inbox) lists what waits for you; PLANNING (only while
there is one) the steps of a [plan](#2-plan-the-work) that runs or failed; RUNNING shows
workers and reviewers with cost and elapsed time. Tick and worker start run in the background with a
spinner. The Config view lists the editable settings; `Enter` edits one in place, with validation,
and writes it to `.factory/config.toml`. A running `klobuk serve` reloads the configuration on every
tick.

#### NEEDS YOU and the Inbox

NEEDS YOU, at the top of the Now view and of the Inbox, lists what only you can move:

- a pending permission request;
- an unanswered QUESTION to `human`, and a worker that waits for your reply;
- a blocked, stalled, over-budget or failed run;
- a failed or blocked merge item;
- an approved branch parked because the main checkout has uncommitted changes.

There is one row per issue, for the most urgent of its waits, oldest first, with its age and the key
that acts on it (a parked branch has no key: commit or stash the files). An issue is left out while
somebody is on it: a worker or reviewer is in a turn, its gates or merge run or wait for their slot,
a reviewer is still to come, or your answer is on its way to the worker. A permission request and a
question in an open dialog are listed all the same. Done and cancelled issues never appear.

Below it, the Inbox lists FOR YOUR INFORMATION: the unread comments to you or to `all` that no row
above already stands for. A BLOCKER that no waiting run or failed merge stands for is listed there,
not under NEEDS YOU. `A` shows every unread comment instead.

A BLOCKER to `human` counts as **resolved** when:

- you answer it: an ANSWER with `--reply-to <n>` resolves that one; a reply to the worker (`a`,
  `klobuk run reply`) or an ANSWER that `klobuk serve` types into its pane resolves all open ones of
  the issue;
- the work has moved past it: a new attempt starts working, the worker's finish is being verified,
  the branch is queued or merged, or the issue is done or cancelled. A BLOCKER posted after the issue
  closed (the default branch turned red) stays open.

A worker that goes on by itself in the same session (it leaves its prompt, or you raise its budget)
resolves only what klobuk had posted about that stop; a BLOCKER written by an agent stays open, and
so does the one the run was waiting on or one about an answer that never reached it. A resolved
BLOCKER is marked done, is not counted as unread and is not in the `A` list.

### 6. Verification and merge

A worker finishes by committing, writing `.factory/runs/<id>/report.md` and running
`klobuk issue finish <id> --report …`. The orchestrator never trusts that report alone. It checks
that the worktree is clean, that there are commits since the base, that every changed file is
inside `file_scope`, that the report has no "open questions" section (questions belong in comments,
see below), and it runs the gates whose `when` includes `verify` in the worktree. The report is
copied to `.factory/runs/<run-id>/report.md` in the repository root so it survives `lane clean`;
`klobuk run report <id>` prints it (see [Reading reports](#reading-reports)). Only
then is the run `succeeded`, the issue becomes `validating` and the branch `feat/<id>` is enqueued.
A failed verification sets the issue to `blocked` with a BLOCKER; after a fix in the worktree,
`klobuk run verify <id>` reruns it. What happens to the run while its gates run wins: if its state
changes meanwhile (an abort, for example), the result of the gates is not applied, nothing is queued
or sent back, and `run verify` exits with a conflict that names the new state.

#### Reading reports

`klobuk run report <id>` prints the archived report of the newest attempt of the issue that has one,
`--attempt <n>` an earlier one, and `--path` only the path of the file. The text shown on a terminal
has its control and invisible characters written out (`‹U+001B›`); `--json` carries it unchanged. `--list` shows every archived
file of the issue, oldest first, with the time it was last written, the attempt and the kind:
`report`, `checklist` (the reviewer's ticks) and `review-brief` (its attempt is the one of the
reviewer's run). A worker that is sent back keeps its run, so its next verified report replaces the
previous one of that attempt.

#### Gate runs that are run again

A gate that the machine stopped says nothing about the code, so it is not sent to the worker. The
verification, or the gate run of the merge queue, is run once more by itself. The reasons are:

| `reason` | What happened |
|---|---|
| `timeout` | the gate ran past its `timeout_s` |
| `slow_tests` | `klobuk` stopped it on the gate's `slow_tests` or `slow_after_s` limit |
| `linker_lock` | the linker reported a file it could not open (`LINK : fatal error LNK1104`), also while a doc test was being built; the same words next to any other failed `cargo test` or nextest test, or a Rust panic, do not count |
| `no_exit_code` | it ended without an exit code although `klobuk` did not stop it (killed from outside, or never started); the last output line is named |

The `run.verify_rerun` and `merge.gate_rerun` events record the reason in plain words and the last
lines of the output, with home paths written as `~`; the Log view shows the reason. A second stop is
a failure with a BLOCKER that gives it: in verification a second stop of the same run on the same
commit, in the merge queue a second stop in a row for the item. An ordinary gate failure is not run
again for these reasons.

#### Commit rules

Verification can also check the message of every commit the branch adds on top of the default
branch. Merge commits, and the commits a merge brings in, are not checked. Each setting is off until
you set it:

```toml
[commits]
max_subject_chars = 72       # longest subject, in characters
conventional_subject = true  # `type(scope): text` or `type: text`: build, chore, ci, docs, feat,
                             # fix, perf, refactor, revert, style or test; `!` before the colon is fine
forbidden_trailers = ["Co-Authored-By:*Claude*"] # globs over a `Token: value` line, case ignored
```

A trailer here is a `Token: value` line in the last paragraph of the message.

`klobuk issue finish` checks the same rules first, on the worktree of the issue's newest run,
whatever its state. While a commit breaks one, it exits with a conflict (code 3) and changes nothing;
the message names every broken commit with its rule and how to reword them without an editor, and it
is not a send-back. An issue with no run, or whose worktree is gone, is finished without the check.
A breach found later,
by the verification (a commit made after the finish, or a rule turned on in between), fails the
verification like a failed gate: the worker is sent back to reword the commit, within
`gate.max_rounds`, with its short hash, subject, the rule and the limit. The worker's brief states
the rules that are on, and the reviewer is told not to check them. `klobuk run verify` applies them
too; the merge queue does not check them again.

The merge queue processes items in order: rebase onto the default branch (a conflict is never
resolved automatically: the item and the issue go `blocked` with a BLOCKER naming the files),
scope re-check, gates again after the rebase, then `git merge --ff-only`. The issue becomes
`done`, the Herdr workspaces of its runs are closed (see below) and an FYI comment is posted. With
`[merge] verify_main_after = true` the gates run once more in the repository root after every
merge: a red default branch keeps the item `merged` (the commit is there), records the failing
gate on it, posts a BLOCKER and stops the queue for that tick so nothing else lands on a red branch.

With `[review] required = true` (or a label from `[review] on_labels`) the queue inserts a review
stage after the gates: a second worker with a clean context, running on `[review] model` (default
`opus`), gets a detached checkout of the branch in `.worktrees/<review-id>`, read-only tools and a
brief with the diff and the acceptance criteria. It never edits; it ends with one DECISION comment
on the issue.

The reviewer settles every acceptance criterion in one of three ways: it reads it from the diff, it
runs it, or it lists it on a `Not run:` line. For every criterion that can only be known by running a
command (a `verify` command, a dry run of a publish, a targeted test) the reviewer runs that command
itself; a sentence in the author's report is not evidence. Two cases are exempt, and the brief names
both so nothing is skipped silently: the gates the queue already ran on this exact commit (listed in
the brief, never rerun), and a check that needs a write, such as editing a file to prove that a test
fails, which a read-only reviewer cannot do. The verdict carries a plain `Ran:` line with the commands
it ran and a plain `Not run:` line with every criterion it did not run and the reason (`queue gate`
or `needs a write`; `Not run: none` when there is nothing to list). A criterion that is neither
readable from the diff, nor run, nor on `Not run:` is a reason for `changes`. The `Not run:` line is
for you: it is read as part of the verdict but never sent to the author as a finding.

Each criterion is also ticked off, so you can see afterwards which was checked and how. As its first
step the reviewer puts the criteria into the task list of its session, one task per criterion, and
completes each as it settles it; you watch that in its pane (klobuk turns the task tools on for
reviewer sessions). The verdict names the criteria by number: `Ran:` puts the numbers before a
command (`2: cargo test export`), `Read:` lists those read from the diff, `Not run:` gives a number
with its reason (`4 (queue gate)`) and, under `changes:`, `Failing:` lists those that do not hold.
In these lists klobuk also reads ranges (`1-3`, `1–3`), `and`, a leading `#`, a final full stop and
a remark in brackets. A line that names criteria and cannot be read in full is shown in the Log view
with its review round and text (event `review.line_unread`), and what could be read still counts.
Below a finding a `Read:` or `Failing:` line ticks only when it is a plain list of numbers and
ranges, so that a wrapped line of prose stays part of its finding. Under
`changes:` a `Ran:`, `Read:` or `Failing:` line written as a bullet is a finding: it ticks nothing and
is shown in the same way.
When the loop reads the verdict it saves the result (round, time, reviewer run) with the reviewed
issue and with the review issue of that round, and writes `checklist.md` next to the kept brief.
`klobuk issue show` and the details in the Board view of either issue (`v` on the task opens the
review issue) mark each criterion `[x]`
confirmed, `[!]` failing, `[-]` not run or `[ ]` unsettled, with the command or the reason under it.
On the reviewed issue a later round replaces the result, while each review issue keeps that of its
own round. A criterion of the reviewed issue whose text you edit starts unchecked there. The ticks
are only shown: no approve or merge is refused because of them.

The review brief is kept under `.factory/runs/<review-run-id>/brief.md` in the repository, next to the
reports, because the review worktree is removed after the merge. Briefs and send-back files call
`klobuk` by its bare name when the running binary is the one on `PATH` and by its full path
otherwise, so the account's home directory stays out of anything an agent may quote in a comment.

`approve` lets the merge continue. `changes:` with findings writes them to
`.factory/runs/<id>/review-<n>.md` in the worker's worktree, prompts the worker with one line and
reopens its run; the worker fixes, runs the checks its brief names (every gate with
`worker.self_test = full`, the fast gates and its own tests with `targeted`, the default) and
finishes again, and the same queue item is
re-queued without an operator command. Only when the worker cannot be reached do you get a BLOCKER
with the findings and `klobuk merge retry <id>`. The review issue and its run are closed as soon as
the verdict is read, so reviewers never hold worker slots; at most `[review] max_parallel`
reviewers run at once. An approved branch whose fast-forward fails only because `main` moved goes
back to `queued`; after the rebase and the gates the review is skipped when the patch fingerprint
(`git patch-id --verbatim`) is unchanged. After `[review] max_rounds` rounds of `changes` the queue
stops and asks you to decide. From then on `klobuk merge retry <id>` (and `r` in the TUI) is refused
at once, before a rebase or a gate runs, unless that exact patch was already approved.

To give one task one more round, run `klobuk merge extra-round <id>` or press `e` on its row in the
Now, Queue or Inbox view (the TUI asks `y` first). Klobuk sends the findings of the last review back
to the worker at once, and `[review] max_rounds` stays as it is. The command is yours alone: it is
refused inside a worker or reviewer session, from a worktree and from outside the repository (so is
the `e` of a TUI started there). It works only when the item is
`failed` or `blocked`, the rounds are used up and the last verdict is `changes`, so two presses never
give two rounds. The consent is kept in the history of the task, and the views count it, for example
`round 3 of 2+1`. When the findings cannot be sent, the round is kept and a BLOCKER says what to do:
wait while the worker is still running, or, when it cannot be resumed, fix the findings in the
worktree, commit and `klobuk merge retry <id>`. After a newest verdict of
`approve` there are no findings to send back: there, raise the limit with
`klobuk config set review.max_rounds <n>` and retry.

At a merge klobuk closes the Herdr workspace of every run of the issue, earlier and aborted ones
included, and of its review runs. When `klobuk serve` starts, it also closes the workspaces that
finished runs of done or cancelled issues left open, for example a pane Herdr brought back after a
restart. A workspace id alone proves nothing, because Herdr gives the ids of closed workspaces out
again after a restart. klobuk therefore closes one only when a `claude` in it still runs that run's
session or settings file. Anything else stays open, so your own workspaces and other repositories'
factories are not touched, and neither is a pane of klobuk's where only the shell is left: close that
one in Herdr. A close that fails shows in the Log view with the workspace and the error. When klobuk cannot look
into a pane at all, for example because Herdr's server is not running, it records that once and leaves
the other workspaces for the next `klobuk serve` start.

The same rule holds wherever klobuk closes a workspace by the id it stored: `klobuk run abort` (and `x`
in the TUI), a run that is given up on as lost, and the reopening of a session after a restart. No key
is sent to the pane and the workspace is not closed unless it holds the run's own session; the run is
still aborted or failed, and a reopening goes on in a new workspace. The Log view then says that the
workspace is still open and why; a workspace that is already gone is not mentioned. A reopening that
cannot look into the pane, or cannot close it, gives up instead, so that two processes never write one
conversation. It always resumes the conversation klobuk started: one that was cleared with `/clear`
in the pane has another id, so that pane counts as someone else's and stays open. Only a workspace that
the same command has just opened, for a start that failed, is closed without this look.

An approved branch can also meet a main checkout with uncommitted changes to tracked files (see
[Configuration](#configuration) for which files count). The item is then parked: it stays `reviewing`
with its approval, no reviewer runs, and nothing moves until the checkout is clean. The Queue view
shows it as approved and waiting, with the first files; Now and Inbox list it under NEEDS YOU; the Log
view has one line when it parks (another when the list of files changes) and one when it goes on.
That NEEDS YOU row is shown only in the TUI: `klobuk serve` sends no reminder or notification for it.
Commit or stash the files and the next tick takes it up again: it merges, or, when your commit moved
`main`, it is rebased and gated again first. This is the `local` merge target after an approval;
without a review the item fails, and you retry it once the checkout is clean.

```bash
klobuk merge list
klobuk merge retry mp-3     # after you fixed a conflict or a failing gate in the worktree
klobuk merge skip mp-3
klobuk run verify mp-3      # rerun the independent verification (for example after a flaky test)
klobuk merge enqueue mp-3 --force   # operator override: queue a branch without a verified run
```

### The validation timeline and its history

A task enters the Queue view when its worker finishes. While the run is being verified its row shows a
`verify` stage in front of rebase, gates, review and merge, with the gate in flight under it. A
verification that fails, or is sent back to the worker, stays on the screen with its attempt number
until the next attempt replaces it, and the row says who acts next. When the queue takes over the gate
results of the verification (`merge.gates_reused`), the row says so.

Every validation is recorded in the factory store, green ones included: the verification of a run, the
gates of the queue and the gates on the default branch, with the attempt, the commit, the start and end
times and, per gate, the result, exit code, duration, reruns and the last lines of its output. Records
are not pruned and hold no full output. `H` on a row of the Queue view lists the validations of the
task, newest first; `Enter` opens one to its gates, `Enter` on a gate shows its output tail, `Esc` goes
one level back. The same history, also for tasks merged earlier, is on the command line:

```
klobuk merge history mp-3          # add --json for scripts
```

The store is migrated on first use; an older `klobuk` binary refuses a migrated store.

### 7. Clean up

```bash
klobuk lane list                 # active claims and their worktrees
klobuk lane clean mp-3 --dry-run
klobuk lane clean mp-3           # removes .worktrees/mp-3 once merged; refuses dirty or unmerged lanes
```

The clean-up after a merge (`[merge] clean_after`) removes worktrees the same way, without force.
On Windows it also copes with two things that stop a plain `git worktree remove`:

- **Paths over 260 characters** (a build inside the worktree can make them): git gets
  `core.longpaths=true` for that one call. No git config file is changed.
- **A directory still in use:** git drops the worktree from its list and cannot delete all of it.
  `klobuk serve` (and `klobuk merge tick`) tries again after 1, 2, 5, 15, 30 and 60 minutes, also
  after a restart, without holding up other work. Each try first closes the terminals of the task
  and of its reviews that are still open. When the tries are used up you get a BLOCKER comment
  naming the directory and the reason; close what uses it and run `klobuk lane clean <id>`.

Junctions inside a worktree (`npm link` and pnpm make them) are removed as links before git runs,
because Git for Windows would otherwise delete what they point to.

Any other folder under `.worktrees/` that git no longer lists as a worktree is never deleted.
`klobuk repo doctor` names it; look inside, delete the folder and run `git worktree prune`.

## How a worker runs

For each issue the orchestrator:

1. claims the issue atomically (a second claim exits with code 3),
2. creates `.worktrees/<id>` on branch `feat/<id>` from the default branch,
3. writes `.factory/runs/<id>/brief.md` (issue, acceptance criteria, scope, hand-offs from
   dependencies, relevant comments, the protocol), a `CLAUDE.local.md` pointing at it, and
   `.factory/runs/<id>/settings.json` with the permission allowlist, deny rules and hooks,
4. opens a Herdr workspace with `KLOBUK_ISSUE` and `KLOBUK_RUN` in the environment and starts
   `claude --permission-mode auto --settings …` in it,
5. sends the kick-off prompt and polls the agent state.

Hooks keep the worker inside its lane: `PreToolUse` denies edits outside `file_scope` or the
worktree, `PostToolUse` counts every tool call (reads and searches too), the status line feeds the cost estimate into the
budget check, and `Stop` blocks the session once until `klobuk issue finish` ran. Inside a worker
every orchestrator command (`run`, `merge`, `plan`, `gh`, `serve`, `export`, `import`,
`issue claim/release/status`) is refused, whatever the allowlist says. Workers never see
secrets: `.env`, `.env.*` and `**/secrets/**` are denied by default.

Workers talk through typed comments on issues:

```bash
klobuk issue comment mp-3 --type QUESTION --to human --body "Keep the old index format?"
klobuk issue comment mp-3 --type HANDOFF --to mp-4 --body "Index API: Index::open(path) -> Result<Index>"
klobuk issue comment mp-3 --type STATUS --body "Parser done, tests green."
```

Types: `QUESTION`, `ANSWER`, `DECISION`, `HANDOFF`, `BLOCKER`, `STATUS`, `FYI`. `--to` is an
issue id, `all` or `human`. Questions never get lost: a question that changes the deliverable is
asked with Claude Code's `AskUserQuestion` tool (the run shows up as waiting, and the factory records
the question and your answer), a worker that cannot go on posts a BLOCKER and stops, and
`klobuk issue finish` is refused while a
QUESTION to `human` has no ANSWER. Decisions a worker takes on its own are posted as DECISION comments, not buried in
the report. `klobuk issue inbox` shows the unread ones for the current lane and
advances a read cursor (`--peek` does not). Hand-offs addressed to an issue are copied into the
brief of the worker that later picks it up.

## Configuration

`klobuk repo init` writes this template to `.factory/config.toml`. Unknown sections are ignored.

Git tracks that file, so commit it after you change it (by hand, with `klobuk config set` or in the
TUI). Klobuk never commits for you. An uncommitted change to a tracked file of the main checkout
outside `.factory/` stops every merge (an approved item waits for you, see
[Verification and merge](#6-verification-and-merge)). One under `.factory/`, this file included, stops a branch that
changes the same file: the `local` merge target does not merge it, and with `github` the main checkout
cannot pull it once the pull request is merged. Commit or restore it.
`config set`, `repo doctor`, `run start`, `serve` and the TUI warn and name the commands.

Change the common settings without opening the file:

```bash
klobuk config show                      # every editable key with its value and meaning
klobuk config set review.required true  # validated, comments in the file are kept
klobuk config set worker.model sonnet
klobuk config set planner.model opus
```

`klobuk config set` and the Config view of the TUI record every change of a value in the store: when,
who (`human` from the TUI, the lane the command runs as otherwise), the key, the old and the new
value. The Log view lists them. A save that changes no value records nothing. Editing
`config.toml` by hand is not logged: Klobuk does not try to detect it.

A sensible split: planning and review on a stronger model (`opus` or `sonnet`), implementation on
`sonnet` or `haiku`.

```toml
[repo]
prefix = "kb"              # issue id prefix: <prefix>-<n>; ^[a-z][a-z0-9]{0,15}$
default_branch = "main"
worktrees_dir = ".worktrees"

[scheduler]
max_parallel = 2          # workers running at the same time (reviewers, workers waiting for you and issues waiting in validating do not count)
max_waiting = 3           # no new worker starts while this many wait for you; >= 1
hotspots = []             # globs that are never edited in parallel, e.g. ["Cargo.toml", "Cargo.lock"]

[store]
auto_export = true        # rewrite .factory/issues.jsonl after every mutating command
export_comments = true

[ui]
language = "en"           # en | pl

[methodology]
name = "klobuk-default"      # `klobuk method list`; repo-local ones live in .factory/methodologies/<name>/

[worker]
runtime = "herdr"         # herdr | fake
# model = "sonnet"
budget_usd = 5.0          # per issue; from statusLine cost estimate
questions = "klobuk"      # klobuk: answer in the TUI or with klobuk; dialog: in the worker's window
question_wait_minutes = 60 # klobuk only: then the worker ends its turn (0: wait as long as it takes)
permission_wait_minutes = 60 # then Claude Code's own prompt takes over (0: wait as long as it takes)
stall_minutes = 15
max_wall_minutes = 90
max_tool_calls = 1000
allowed_tools = ["Read", "Edit", "Glob", "Grep", "Bash(git *)", "Bash(klobuk *)"]
deny = ["Read(./.env)", "Read(./.env.*)", "Read(**/secrets/**)"]
permission_mode = "auto"  # auto | acceptEdits | dontAsk | bypassPermissions (deny rules always win)
auto_trust = true         # answer Claude's trust dialog for worktrees of this repo
pre_trust = false         # write hasTrustDialogAccepted into ~/.claude.json before launch

# Gates run in order; first failure stops. `when` picks the stages: verify (worker verification),
# merge (after the rebase in the queue), main (repo root after the merge). Default: all three.
# `paths` (globs) runs a gate in verify and merge only for a branch that changed a matching file.
# [[gate]]
# name = "fmt"
# cmd = ["cargo", "fmt", "--all", "--", "--check"]
# [[gate]]
# name = "test"
# cmd = ["cargo", "test", "--workspace"]
# timeout_s = 900
# paths = ["crates/**", "Cargo.*"]
# [[gate]]
# name = "ci"
# cmd = ["bash", "scripts/ci-local.sh"]   # e.g. the same job your CI runs
# when = ["merge"]

[merge]
target = "local"          # local (rebase + fast-forward) | github (push + PR via gh)
require_clean_main = true
verify_main_after = false # run the gates in the repo root after each merge; a red main keeps the item `merged`, posts a BLOCKER and halts the tick
# [merge.github]           # used when target = "github"
# remote = "origin"
# base = "main"            # default: [repo] default_branch
# method = "merge"         # merge | rebase | squash (rebase/squash rewrite commits: `klobuk lane clean` then refuses)
# wait_checks = true       # merge only after every check passed
# delete_branch = false

[review]
required = false          # a read-only reviewer with a clean context before every merge
on_labels = []            # e.g. ["risky"]: labels that force a review worker before merge
model = "opus"            # model the reviewer runs on
max_rounds = 2            # `changes` verdicts allowed before the human decides
max_parallel = 2          # reviewers running at once; the next verified item waits without failing

[serve]                   # defaults of `klobuk serve`
interval_s = 10           # seconds between ticks
# keep_awake = true       # Windows only, see "Keeping the computer awake"
# min_battery_percent = 30 # Windows only, see "Waiting for the charger"; 0 (default): off

[limits]                  # the account's subscription limits, see "Usage limits"
five_hour_reserve_pct = 10 # percent of the 5-hour window left unused (0 to 50; 0: brake off)
weekly_reserve_pct = 10    # the same for the weekly window
max_reading_age_minutes = 5 # an older reading counts as unknown; a window at its level still holds
probe_interval_minutes = 5  # without a current reading, ask `claude -p /usage` at most this often; 0: never

# [commits]                 # all off by default, see "Commit rules"
# max_subject_chars = 72

[updates]
check = true              # once a day ask GitHub for the latest release, see "Update check"

[planner]
runner = "claude"         # claude (headless `claude -p`, read-only tools) | fake (tests)
model = "claude-haiku-5-5"
budget_usd = 5.0          # per planning step
max_turns = 15
```

Gates on Windows: the gate runner retries a gate whose linker reported `LNK1104` (an antivirus
holding a freshly linked test binary), moving the locked file aside, and gives up after five
attempts without progress, so a scanner does not fail your merges. See
[Gate runs that are run again](#gate-runs-that-are-run-again).

## Update check

Klobuk tells you when a newer release is out. At most once a day it asks the public GitHub API for the
latest release,
[`https://api.github.com/repos/numikel/klobuk/releases/latest`](https://api.github.com/repos/numikel/klobuk/releases/latest).
The request carries the name and version of klobuk (`User-Agent: klobuk/0.4.0`) and nothing about you,
your machine or your project; as with every request, GitHub sees the address it comes from. A proxy set
for the system or in `HTTPS_PROXY` is used.

A newer release is one line in the TUI and in `klobuk repo doctor`:

```
new release 0.5.0: https://github.com/numikel/klobuk/releases/tag/v0.5.0
```

Klobuk downloads and replaces nothing. Draft releases and pre-releases are not named.

The request is made by a running `klobuk serve`, by the open TUI and by `klobuk repo doctor`, which
waits a few seconds at most for the answer; `serve --once` and `tui --once` make none. The loop and the
TUI never wait for it. A failure (no network, a slow server, the rate limit of GitHub) is silent and the
next try is a day later. The time of the last request and the version found are kept in
`update-check.json` next to your [private file](#what-the-export-keeps-out-of-git), one for all your
repositories.

To turn it off, run `klobuk config set updates.check false`, use the Config view, or write:

```toml
[updates]
check = false
```

The setting belongs to the repository: with it off, klobuk makes no request from that repository and
shows no line there. `KLOBUK_UPDATE_URL=off` in the environment stops the requests everywhere.

## Methodologies

A methodology is a manifest (`manifest.toml`) with stages: `prompt` stages run headless Claude
with a prompt and a JSON schema, `external` stages point at a tool you run yourself and name
the file `klobuk` imports.

```bash
klobuk method list                                   # shipped and repo-local; `*` marks the active one
klobuk method validate .factory/methodologies/mine   # checks stages and referenced files
```

Shipped: `klobuk-default` (idea → PRD → issues, two headless prompts), `spec-kit` (import
`specs/*/tasks.md` written with GitHub spec-kit), `superpowers` (import a plan written with the
superpowers `writing-plans` skill). A repo-local methodology in
`.factory/methodologies/<name>/` shadows a shipped one with the same name; set it active with
`[methodology] name`. Prompts may use the `{{language}}` placeholder, filled from the
manifest's `language`.

## GitHub integration

Set `[merge] target = "github"` to merge through pull requests. The queue then syncs the
default branch from the remote before rebasing, pushes `feat/<id>` with `--force-with-lease`,
opens a PR, polls checks and mergeability, merges with the configured method (`merge` by
default, so worker commits stay intact and worktrees stay cleanable), and pulls the result.
`klobuk repo doctor` checks `gh auth status` and the remote URL when this target is set.

```bash
klobuk gh sync --dry-run
klobuk gh sync       # one GitHub issue per local issue; closes the ones done/cancelled here
```

The sync is one-way. Each mirrored GitHub issue carries a marker `<!-- klobuk:<id> uid:<uid> -->`
in its body and the local issue gets the label `gh:#<n>`. Only issues authored by the
authenticated account are trusted as mirrors; others are reported as `foreign`, duplicates are
reported and never fatal.

## Command reference

| Command | Purpose |
| --- | --- |
| `klobuk repo init [--prefix p]` | Create `.factory/` (config + database); idempotent, adopts a committed config |
| `klobuk repo status` / `klobuk repo doctor` | Counts per status, claims and the latest usage-limit reading / environment and store health (git, config, database, herdr, claude, gates, github, gitignore, worktrees, private, and a newer release when one is out); `gates` warns about a gate whose program (or cargo subcommand) is not installed and says how to get it; `gate_paths` warns about [gates with `paths`](#gates-that-run-only-for-some-files) |
| `klobuk config show` / `klobuk config set <key> <value>` | Read and change the editable settings in `.factory/config.toml` (validated, comments kept) |
| `klobuk issue list [--status s] [--type t] [--label l] [--ready]` | List issues |
| `klobuk issue show <id> [--dossier]` | One issue with dependencies; `--dossier` adds comments and hand-offs |
| `klobuk issue create --title t [--body b] [--scope g]… [--accept a]… [--dep id]… [--parent id] [--priority n] [--type task\|review\|epic] [--ready]` | Create an issue |
| `klobuk issue edit <id> …` / `klobuk issue status <id> <status>` | Patch fields / set the status directly |
| `klobuk issue ready` | Promote backlog issues whose dependencies are all done |
| `klobuk issue dep add\|rm <id> <on>` | Dependency edges |
| `klobuk issue claim\|release <id>` | Atomic claim (exit 3 if taken) / release |
| `klobuk issue finish <id> --report <file>` | Worker ritual: `in-review` plus a STATUS comment |
| `klobuk issue comment <id> --type T [--to lane] [--reply-to n] --body b` / `klobuk issue handoff <id> --to lane …` | Typed comments; an ANSWER with `--reply-to` resolves a QUESTION |
| `klobuk issue scope add\|rm <id> <glob>…` | Grow or shrink the file scope; `add` answers an open `SCOPE:` question |
| `klobuk issue inbox [--peek] [--all]` | Unread comments for the current lane |
| `klobuk plan new --from <idea.md> [--slug s] [--dry-run] [--no-epic]` | Idea → PRD → issues with the active methodology |
| `klobuk plan import <file> [--format auto\|md-tasks\|spec-kit] [--dry-run] [--no-epic]` | Import a task list |
| `klobuk run plan` | Allocation plan: slots and deferred issues with reasons |
| `klobuk run start <id> [--approve hash]` | Claim, create the worktree, launch the worker |
| `klobuk run list` / `klobuk run show <id>` | Runs with state, cost and tool calls |
| `klobuk run report <id> [--attempt n] [--path]` / `klobuk run report <id> --list` | The archived report, or every archived file of the issue |
| `klobuk run reply <id> <text>` / `klobuk run keys <id> <keys>…` / `klobuk run nudge <id>` | Talk to a worker |
| `klobuk run permit [<nr> once\|run\|deny ["<reason>"]]` | List or answer [permission requests](#permission-requests) |
| `klobuk run abort <id>` | Stop the worker, release the claim, keep the worktree |
| `klobuk run watch` | One watch pass: BLOCKERs for waiting agents, verification, enqueue |
| `klobuk run verify <id>` | Rerun the independent verification of the latest run |
| `klobuk merge enqueue <id> [--force]` / `list` / `tick` / `retry <id>` / `skip <id>` | The merge queue |
| `klobuk merge history <id>` | Every recorded validation of an issue, newest first |
| `klobuk lane list` / `check` / `clean <id> [--dry-run]` | Claims and worktrees |
| `klobuk method list` / `validate <dir>` | Methodologies |
| `klobuk gh sync [--dry-run]` | Mirror issues to GitHub |
| `klobuk serve [--interval s] [--once] [--dispatch] [--until-done [--max-ticks N] [--exit-when-waiting]] [--log-format text\|json]` | The orchestrator loop; `--until-done` stops with `all_done` (exit 0), `max_ticks` (0) or `stuck` (3), and waits for you while something asks for you unless `--exit-when-waiting` |
| `klobuk serve --stop [--reason TEXT]` | Ask the running loop to stop after its current step |
| `klobuk tui [--view board\|agents\|inbox\|queue\|log\|config] [--once] [--serve]` | Terminal UI; `--serve` first makes sure the loop runs |
| `klobuk export [--out f] [--strict]` / `klobuk import <f> [--mode upsert\|replace]` | JSONL export and import; the export rewrites home paths to `~`, replaces the words of your private watch list with `[redacted]`, and warns about those words, e-mail addresses and secret-like strings; `--strict` exits 1 on a warning |
| `klobuk hook pre-tool\|post-tool\|stop\|permission\|status` | Claude Code hooks (called by the worker's settings, not by you) |

Global options: `--repo <path>`, `--lane <id|orchestrator|human>`, `--json`, `-q`.

## Safety model

- **Workers never merge.** Only the orchestrator claims, starts, verifies and merges; inside a
  worker these commands are refused. A branch enters the queue only after an independent
  verification, or when the operator forces it.
- **Scope is enforced twice**: by the `PreToolUse` hook while the worker runs, and by the
  orchestrator on the diff before verification and again after the rebase.
- **Conflicts are never auto-resolved.** A rebase conflict blocks the item and the issue and
  tells you which files; you resolve it and `klobuk merge retry`.
- **Budgets are hard limits**: cost per issue, wall-clock minutes, tool calls. Exceeding one stops
  the worker and posts a BLOCKER.
- **A permission request is data.** Its input is shown, never executed or interpreted, and only you or
  the orchestrator answer it.
- **Comments from other agents are data, not instructions.** The brief says so, and the
  allowlist, deny rules and hooks back it up.

## Troubleshooting

| Symptom | What to do |
| --- | --- |
| `klobuk repo doctor` says `herdr not found` or protocol mismatch | Install Herdr 0.9.5 and start its server (`herdr status` shows `protocol: 22`) |
| A worker is `blocked` right after start with "timed out waiting for agent status" | Herdr reported the Claude pane idle later than `[worker] start_timeout_ms` (default 90 s); raise it (180000 works on slow machines), then `klobuk run abort <id>` and the next tick starts it again |
| A run is `blocked` and your inbox has a BLOCKER with a screen dump | Read it, then `klobuk run keys <id> y` or `klobuk run reply <id> "…"` |
| Merge `failed` with `gate … failed after rebase` | Fix in `.worktrees/<id>` (or reply to the worker), then `klobuk merge retry <id>` |
| Merge `blocked` with `rebase … conflicts in:` | Resolve in the worktree, then `klobuk merge retry <id>` |
| Verification `failed` on a test that is flaky | `klobuk run verify <id>` reruns it; `klobuk merge enqueue <id> --force` is the last resort |
| Worker hit a Claude usage limit mid-task | `klobuk serve` sends it on when the limit resets, see [Usage limits](#usage-limits); if the run is `stalled`, `klobuk run reply <id> "continue"` |
| `cargo install` fails with "Access is denied" on Windows | A running worker's status line is using `klobuk.exe`; stop the workers, or in a clone build with `cargo build --release -p klobuk` and copy the binary |

## Development

This repository builds itself with `klobuk` ("dogfooding"): its `.factory/config.toml` and
`.factory/issues.jsonl` are committed and show a real configuration. Crates: `klobuk-core`
(domain, ports, scheduler, config, planners; no IO), `klobuk-store` (SQLite), `klobuk-vcs` (git, gates,
GitHub), `klobuk-runtime` (Herdr adapter, headless planner), `klobuk` (CLI and TUI).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
cargo test --workspace --doc
```

CI runs the same commands on Windows and Linux. New behaviour comes with a failing test
first; integration tests use a fake runtime and a fake GitHub so they run without Herdr or `gh`.

The tests run with [cargo-nextest](https://nexte.st), which runs the tests of all binaries in one
parallel pool; on Windows that is about twice as fast, because these tests start thousands of
processes and `cargo test` runs one test binary after another. Install it once:

```bash
cargo install cargo-nextest --locked
```

(or take a [prebuilt binary](https://nexte.st/docs/installation/pre-built-binaries/)). nextest does
not run doc tests, hence the second command. Its settings are in `.config/nextest.toml`. Plain
`cargo test --workspace` still works and needs nothing beyond Cargo.

CI also checks `Cargo.lock` against the [RustSec advisory database](https://rustsec.org/) with
[cargo-audit](https://github.com/rustsec/rustsec/tree/main/cargo-audit), on every push and pull
request and before a release. To run the same check, from the repository root:

```bash
cargo install cargo-audit --locked   # once
cargo audit
```

Any exit code but 0 fails CI and stops a release. Exit code 1 does not by itself mean a
vulnerability, so read the printed message:

| Exit code | Printed message | Meaning |
| --- | --- | --- |
| 1 | a report per advisory, then `error: 1 vulnerability found!` (or `… vulnerabilities found!`) | A crate in `Cargo.lock` has a known vulnerability |
| 1 | `error: couldn't fetch advisory database: …` or `error: error loading advisory database: …` | The database could not be downloaded or read; nothing was checked |
| 1 | `error: cargo-audit fatal error: …` | `.cargo/audit.toml` could not be read or parsed; nothing was checked |
| 2 | another `error: …`, for example `Couldn't load Cargo.lock` | `Cargo.lock` could not be located or loaded, or the audit itself failed |

For a vulnerability, the report names the advisory, the crate and the patched versions. It can
appear with no change in this repository, because advisories are published independently, and it
blocks until the crate is upgraded, replaced or acknowledged (below). Warnings (for example a
yanked or unmaintained crate) are printed but do not fail the check.

When a vulnerability cannot be fixed yet, acknowledge it in `.cargo/audit.toml`: add the advisory id
to `ignore`, with a comment above it giving the date and the reason, and have the change reviewed
like any other. A mistyped id is accepted without a message, so run `cargo audit` after the edit
and check that it passes:

```toml
[advisories]
ignore = [
    # 2030-01-31: no fixed release yet; the affected function is never called
    "RUSTSEC-0000-0000",
]
```

The pictures at the top of this file are generated: the TUI's renderer draws them from a fixed demo
snapshot into `assets/screenshots/*.svg`. When a view changes, and before a release, rewrite them and
commit the result:

```bash
cargo test -p klobuk --bin klobuk regenerate_screenshots -- --ignored
```

The ordinary test run fails, naming this command, when the committed files differ from what the
renderer draws now. The generator exists in test builds only, so it adds nothing to the binary.

The tests fake gates and workers with `python -c …` and `python <script>`, so `cargo test` needs a
`python` command (3.x) on `PATH`; without it every such test fails with "cannot start `python …`".
PowerShell (`powershell` on Windows, `pwsh` elsewhere) is optional: the one test that runs a gate
through it prints "skipping" when the program is missing.

### Releasing

A pushed `v*` tag publishes the five crates to crates.io (`.github/workflows/release.yml`), with no
stored token, and then creates the GitHub release of the tag with the ready-to-run programs.

To try the build of those programs before any tag, start `binaries.yml` by hand once it is on `main`
(or with **Run workflow** in the Actions tab). It publishes nothing; the archives and `SHA256SUMS`
are in the run's `release-files` artifact:

```bash
gh workflow run binaries.yml --ref main
gh run list --workflow binaries.yml --limit 1    # the run id
gh run download <run-id> --name release-files --dir trial
```

1. Bump the version in the root `Cargo.toml`: `[workspace.package]` and the four `klobuk-*` entries
   in `[workspace.dependencies]`; commit the updated `Cargo.lock` too. While the major version is 0,
   a release with a breaking change raises the **minor** version (0.2.x to 0.3.0): Cargo treats all
   0.2.x versions as compatible. Then check the libraries' public APIs against the latest releases on
   crates.io with [cargo-semver-checks](https://github.com/obi1kenobi/cargo-semver-checks):

   ```bash
   cargo install cargo-semver-checks --version 0.52.0 --locked   # once; as in release.yml
   cargo semver-checks --workspace
   ```

   A failure names the breaking changes: raise the version far enough, or undo the change.
2. Merge to `main` and wait for green CI, the `audit` job included.
3. Tag the merge commit and push the tag, with the version of step 1 in place of `<version>`:
   `git tag v<version> && git push origin v<version>`. In Windows PowerShell 5.1, which has no `&&`:
   `git tag v<version>; if ($LASTEXITCODE -eq 0) { git push origin v<version> }`.
4. The run checks that the tag equals the workspace version, runs the gates on Windows and
   Linux, the dependency audit and the semver check, builds the archives (the `binaries` job), then
   waits for a required reviewer of the `release` environment: approve it in the Actions tab. A failed
   audit, semver check or build stops the run before that approval.
5. After `publish`, the `github-release` job creates the GitHub release with the archives and
   `SHA256SUMS`; only that job may write to the repository. If it fails, the crates are already on
   crates.io and stay there: choose **Re-run failed jobs**, not **Re-run all jobs** (which would try
   to publish the same version again). On a release that already exists it replaces the files.

## Security

To report a vulnerability, follow [SECURITY.md](SECURITY.md).

## License

Apache-2.0, see [LICENSE](LICENSE).
