# From an idea to a working game

Klobuk turns a description of an idea into a finished program. You say what to build and answer
questions. AI agents write the code, check each other's work and join the changes together. An agent
here is a copy of Claude Code, Anthropic's AI tool for programming, that does one task.

This manual is for Klobuk 0.4.0, as of 25 December 2026. You do not need to know how to program.

## You decide, the agents do the work

1. **Idea** (you): you describe in plain words what to build.
2. **Plan** (Klobuk): the planner turns it into a document and a list of tasks.
3. **Approval** (you): you read the list and fix what needs fixing.
4. **Work** (agents): each task gets its own agent and its own copy of the project.
5. **Checks** (Klobuk): Klobuk runs the tests and a second agent reads the change.
6. **Done** (Klobuk): a good change joins the project. A bad one goes back for a fix.

### Choose your path

There are two ways to work:

- **With a helper**: you paste ready prompts into Claude Code. A prompt is a text you give to an AI.
  The helper installs, sets things up, explains and asks for your approval. Best to start with.
- **On your own**: you type the commands and edit the files without a helper. You see exactly what
  happens.

Where the two ways differ, the headings say **With a helper** or **On your own**. Read only yours.
Text under **Both paths**, or before the two headings, is for everyone. You can switch paths at any
step.

### The windows in front of you

You work with a **terminal**: a window where you type commands. On Windows it is PowerShell. You also
have the **Klobuk window**, where you see what the agents are doing and answer their questions.

- **With a helper**: you also talk to the helper, Claude Code, which runs in a terminal. A box that
  follows "Paste into Claude Code" is a prompt for the helper.
- **On your own**: you still need Claude Code, because the planner and the agents that write the code
  are Claude. You take over everything else: installing, settings, checking the tasks and publishing.
  You can paste commands of several lines all at once or one by one. The command `notepad` opens a
  file in Notepad. If it asks whether to create a new file, say yes.

## What you need

- **A Windows computer.** Klobuk is used on Windows every day. On Linux its tests pass, but nobody
  has run a full job with agents there yet. macOS has not been tried.
- **A paid Claude account.** The agents work on your account and use its limits.
- **A GitHub account**, if you want to show the game online. GitHub is a website that stores
  projects. You need it only in step 9.
- **A computer that stays on.** The agents work on it, so it must not fall asleep. Turn off sleep
  mode, or let Klobuk hold sleep off while it works: see
  [Keeping the computer awake](https://github.com/numikel/klobuk#keeping-the-computer-awake).

**What does it cost?** Klobuk shows the cost in dollars at API prices, the prices for paying per use.
On a subscription that is only a conversion, not a bill. While Klobuk was being built, a typical run
of a task cost about 2 USD and a typical review about 1.60 USD; large tasks cost several times more.
Every task has a limit, 5 USD in this example, and the review is counted separately. The planner
costs some too, also in a trial run.

**Account limits.** By default Klobuk leaves 10% of the 5-hour and weekly limits of your account
unused. When it gets there it pauses, and it goes back to work by itself once the limit resets.

**Claude Code** has to be installed by hand. Open PowerShell (Start menu, type "PowerShell") and
enter:

```powershell
irm https://claude.ai/install.ps1 | iex
```

Then open a new terminal window, type `claude` and sign in. On Linux and macOS use the command from
the [setup page](https://code.claude.com/docs/en/setup).

## Build Tetris, step by step

Create an empty folder called `tetris`, best in a place with no spaces in the path, for example
`C:\projects\tetris`. Open a terminal in it.

- **With a helper**: type `claude` and keep that window open. All the prompts go there.
- **On your own**: type all the commands in this folder unless a step says otherwise.

The screens and task lists shown here are examples. The planner makes a slightly different plan every
time, so your tasks may have other names and another order.

### 1. Install the programs

You need four programs:

- **Klobuk**, a ready file to download.
- **Herdr**, the program with the windows in which the agents work.
- **git**, which keeps the history of changes.
- **Node.js**, which runs the tests of the game.

#### With a helper

The helper checks what you already have and installs the rest. Paste into Claude Code:

```text
I want to install Klobuk: https://github.com/numikel/klobuk
It is a program that hands tasks to Claude Code agents.

1. Read the "Get started" part of the README in that repository.
2. Check what I already have: git 2.40 or newer, Node.js 22 or newer, Herdr 0.9.5
   (protocol 22), Claude Code and Klobuk.
3. Show me a short list: what is there, what is missing and from which official
   site you will install it. Ask for my approval and only then install.
4. Download Klobuk as a ready file for my system from the latest release:
   https://github.com/numikel/klobuk/releases/latest
   Compare its SHA-256 sum with the file SHA256SUMS of the same release. If they
   differ, stop and do not run anything.
5. Ask me which folder to unpack it to. Explain why that folder has to be added to
   the Path variable of my account, and do it after I approve.
6. At the end run klobuk --version and herdr --version and explain the result
   in plain words.

If Windows or the antivirus blocks something, stop and tell me. Do not work
around it.
```

#### On your own

Check what you already have. You need git 2.40 and Node.js 22, or newer:

```powershell
git --version
node --version
herdr --version
```

Install what is missing. Type only the lines you need:

```powershell
winget install -e --id Git.Git
winget install -e --id OpenJS.NodeJS.LTS
```

Install Herdr 0.9.5 as described on the [Herdr page](https://herdr.dev/docs/install).

**Download Klobuk.** A release is a published version. On the
[page of the latest release](https://github.com/numikel/klobuk/releases/latest), under Assets, click
the ZIP file with `windows` in its name and the file `SHA256SUMS`.

**Check that the file is genuine.** This command shows its checksum, a long code computed from the
content of the file:

```powershell
Get-FileHash $HOME\Downloads\klobuk-*.zip
```

It must be the same as in the file `SHA256SUMS`, which you can open in Notepad. Capital and small
letters do not matter. If it differs, delete the file and download it again.

**Unpack it.** Create the folder `C:\klobuk`, right-click the ZIP, choose "Extract All" and point to
that folder. The file `klobuk.exe` should be directly in `C:\klobuk`. If it is in a folder below,
move it.

**Tell Windows where Klobuk is.** Open the Start menu, type "environment variables" and choose "Edit
environment variables for your account". In the upper list click `Path`, then Edit, New, type
`C:\klobuk` and close both windows with OK.

Close the terminal, open a new one and check:

```powershell
klobuk --version
herdr --version
```

#### Both paths: check the result

**What should happen:** `klobuk --version` shows 0.4.0 or newer. `herdr --version` shows 0.9.5.

**Something else happened**

- **The release page has no files to download**: build Klobuk yourself, as under "I have Rust, or
  another system" below.
- **Windows warns about an unknown publisher**: Klobuk has no paid digital signature. If the checksum
  matches, choose "More info", then "Run anyway".
- **The antivirus blocked the file**: do not turn the protection off. Check the checksum and tell us
  in [Klobuk's issues](https://github.com/numikel/klobuk/issues).
- **"klobuk is not recognized"**: close the terminal and open a new one. If that does not help, check
  the entry in `Path`.
- **You see an older version**: there is a second Klobuk on the computer. `where.exe klobuk` shows
  both, and the first on the list is the one that runs. If the other one was installed with cargo,
  the installer of the Rust programming language, remove it with `cargo uninstall klobuk`.

**I have Rust, or another system**

On Linux download the `tar.gz` archive from the same page. It works on systems from about 2022 or
newer (glibc 2.35), such as Ubuntu 22.04. There is no ready file for macOS. If you have Rust 1.89 or
newer, and on Windows also the Visual Studio C++ tools, you can build Klobuk yourself. It takes a few
minutes:

```powershell
cargo install klobuk
```

### 2. Prepare the project

Klobuk needs to know three things: where the project is, which command checks that the code works,
and what the agents may do.

Two words first. A **repository** is the project folder together with its history of changes. A
**commit** is a saved point in that history. The main, checked version of the project is called the
**branch** `main`.

#### With a helper

Paste into Claude Code:

```text
Prepare this empty folder for a Tetris game built with Klobuk.
Do not write any game code yet.

1. Create a git repository with the branch main. If git does not know my name
   and e-mail address, ask me for them. Tell me that this address will be public
   if I ever publish the project.
2. Create package.json with "type": "module" and "private": true, with no
   dependencies.
3. Create test/smoke.test.js with one simple test (modules node:test and
   node:assert/strict) that passes. Run: node --test
4. Run: klobuk repo init --prefix tet
5. In .factory/config.toml change only these settings:

[scheduler]
max_parallel = 2
hotspots = ["package.json", "index.html"]

[worker]
model = "sonnet"
budget_usd = 5.0
allowed_tools = ["Read", "Edit", "Write", "Glob", "Grep", "Bash(git *)", "Bash(klobuk *)", "Bash(node *)"]

[review]
required = true

[[gate]]
name = "test"
cmd = ["node", "--test"]
timeout_s = 120

   Change keys that are already in the file in place. Add the [[gate]] section.
6. Run klobuk repo doctor and explain every warning in plain words.
7. Commit all the files.
```

#### On your own

Create the repository and two folders:

```powershell
git init -b main
mkdir docs
mkdir test
```

Tell git who you are, if this is your first project on this computer. The address becomes public if
you ever publish the game. GitHub also gives you a stand-in address that hides the real one:
Settings, Emails.

```powershell
git config --global user.name "Your name"
git config --global user.email "address@example.com"
```

Create two files: the description of the project and the first test.

```powershell
notepad package.json
```

Content of `package.json`:

```text
{
  "name": "tetris",
  "private": true,
  "type": "module"
}
```

```powershell
notepad test\smoke.test.js
```

Content of `test\smoke.test.js`:

```text
import { test } from "node:test";
import assert from "node:assert/strict";

test("tests run", () => {
  assert.equal(1 + 1, 2);
});
```

Run the test, add Klobuk and set what you can with commands. The last line opens the settings file.

```powershell
node --test
klobuk repo init --prefix tet
klobuk config set scheduler.max_parallel 2
klobuk config set worker.model sonnet
klobuk config set worker.budget_usd 5
klobuk config set review.required true
notepad .factory\config.toml
```

In the file find the line `hotspots` in the part `[scheduler]` and the line `allowed_tools` in the
part `[worker]`. Replace these two lines with:

```text
hotspots = ["package.json", "index.html"]
allowed_tools = ["Read", "Edit", "Write", "Glob", "Grep", "Bash(git *)", "Bash(klobuk *)", "Bash(node *)"]
```

At the very end of the file add these lines, then save the file:

```text
[[gate]]
name = "test"
cmd = ["node", "--test"]
timeout_s = 120
```

Check the settings and save everything in the history of the project:

```powershell
klobuk repo doctor
git add -A
git commit -m "chore: start the project"
```

#### Both paths: check the result

**What should happen:** the folder now has `.factory` in it: Klobuk's settings and task list.
`klobuk repo doctor` ends with `doctor: OK`. Warnings (`warn`) next to `github` and `loop` are fine:
you are not using GitHub for now, and the loop, the part of Klobuk that hands out tasks, is not
running yet.

**What these settings mean**

| Setting | Meaning |
| --- | --- |
| `max_parallel` | How many agents work at the same time. Two is enough to start with. |
| `hotspots` | Files that two agents never change at the same time. |
| `budget_usd` | The cost limit of one task. Past it the agent stops and asks you. |
| `allowed_tools` | What an agent may always do without asking. For the rest Claude Code decides whether to ask you. |
| `[[gate]]` | A gate: a command that must succeed before a change joins the project. With `paths` it runs only when the task changed [one of those files](#i-already-have-a-project-and-want-to-add-klobuk-to-it). |
| `[review]` | A second agent, the reviewer, reads every change and edits nothing. It costs money but catches mistakes the tests do not see. |

### 3. Describe the idea

This is the most important step. The agents build exactly what you write, so be concrete: numbers,
keys, texts and what not to build. Below is a ready description of Tetris.

#### With a helper

Paste into Claude Code:

```text
Save the text below, starting with the line "# Tetris in the browser", as docs/idea.md.
Do not change anything in it. Then commit it.

# Tetris in the browser

Classic Tetris for one player, running in a desktop browser.

## What must work
- The board has 10 columns and 20 rows.
- There are seven pieces: I, O, T, S, Z, J, L. Each has its own colour.
- Pieces come in random order, but in every group of seven each piece appears
  exactly once.
- A new piece appears in the middle of the top row.
- Controls: the left and right arrows move, the up arrow rotates clockwise,
  the down arrow speeds up the fall, space drops the piece to the bottom,
  P turns pause on and off.
- A rotation that does not fit simply does not happen.
- A full row disappears and the rows above it fall down.
- Points for rows cleared at once: 1 is 100, 2 is 300, 3 is 500, 4 is 800.
  There are no points for dropping a piece.
- The game starts at level 1. Every 10 cleared rows raise the level by 1.
- At level 1 a piece falls one row every 800 ms. Each level makes that time
  70 ms shorter, but never less than 100 ms.
- Next to the board you see the score, level, number of rows and best score.
- The best score stays after the browser is closed (localStorage).
- When a new piece does not fit, "Game over" and the score appear.
  Enter starts a new game.
- All texts are in English.

## How to build it
- Plain HTML, CSS and JavaScript (ES modules), no libraries, no build step.
- index.html is in the main folder, code in src/, tests in test/.
- The rules of the game are separate from the drawing, so they can be tested
  with node --test, without a browser.
- The board is drawn on a canvas element.

## What we do not build
- Sound, a phone version, multiplayer, online scores, a preview of the next
  piece.

## When I will call it done
- You can play a game from start to finish and start a new one.
- Tests cover movement, rotation, clearing rows, points and the end of the game.
```

**I have my own idea, not Tetris.** Paste this instead:

```text
I want to build: [say what in one sentence].

Help me describe it. Ask me one question at a time in plain language, each with
2-3 ready answers and your own suggestion. Ask who it is for, what must work,
what the numbers and texts are, what we do not build and how I will know it is
done. When everything is clear, show me the whole description. After I approve,
save it as docs/idea.md and commit it. Do not write code.
```

#### On your own

```powershell
notepad docs\idea.md
```

Content of `docs\idea.md`:

```text
# Tetris in the browser

Classic Tetris for one player, running in a desktop browser.

## What must work
- The board has 10 columns and 20 rows.
- There are seven pieces: I, O, T, S, Z, J, L. Each has its own colour.
- Pieces come in random order, but in every group of seven each piece appears
  exactly once.
- A new piece appears in the middle of the top row.
- Controls: the left and right arrows move, the up arrow rotates clockwise,
  the down arrow speeds up the fall, space drops the piece to the bottom,
  P turns pause on and off.
- A rotation that does not fit simply does not happen.
- A full row disappears and the rows above it fall down.
- Points for rows cleared at once: 1 is 100, 2 is 300, 3 is 500, 4 is 800.
  There are no points for dropping a piece.
- The game starts at level 1. Every 10 cleared rows raise the level by 1.
- At level 1 a piece falls one row every 800 ms. Each level makes that time
  70 ms shorter, but never less than 100 ms.
- Next to the board you see the score, level, number of rows and best score.
- The best score stays after the browser is closed (localStorage).
- When a new piece does not fit, "Game over" and the score appear.
  Enter starts a new game.
- All texts are in English.

## How to build it
- Plain HTML, CSS and JavaScript (ES modules), no libraries, no build step.
- index.html is in the main folder, code in src/, tests in test/.
- The rules of the game are separate from the drawing, so they can be tested
  with node --test, without a browser.
- The board is drawn on a canvas element.

## What we do not build
- Sound, a phone version, multiplayer, online scores, a preview of the next
  piece.

## When I will call it done
- You can play a game from start to finish and start a new one.
- Tests cover movement, rotation, clearing rows, points and the end of the game.
```

Save the file and commit it:

```powershell
git add docs
git commit -m "docs: describe the game"
```

**I have my own idea, not Tetris.** Keep the same headings and answer these questions under them:

- **The beginning**: what is it and who is it for?
- **What must work**: what are the screens, keys, numbers and texts?
- **How to build it**: in what, with which libraries, how to test it?
- **What we do not build**: what should the agents leave out?
- **When I will call it done**: what will you check at the end?

#### Both paths: check the result

**What should happen:** the project has the file `docs/idea.md`.

### 4. Make a plan

Klobuk's planner reads the description and writes two things: a requirements document (called the
**PRD**) and a list of tasks. It is told not to guess: when something is missing, it writes down a
question for you. First you do a trial run that creates no tasks.

#### With a helper

Paste into Claude Code:

```text
Make a plan from docs/idea.md with Klobuk, as a trial run for now:
klobuk plan new --from docs/idea.md --dry-run

Then read the prd.md file it created under .factory/plan/ and:
1. Sum up the plan for me in five simple sentences.
2. Ask me the open questions from that file one by one, those with the line
   "Blocks: yes" first. Explain each simply, give options and your suggestion.
3. Add my answers to docs/idea.md, commit, and repeat the trial run.

When no blocking questions are left, ask whether to create the tasks. After I
approve, run the same command without --dry-run. If new blocking questions
appear then, ask me those too. Do not run klobuk serve.
```

#### On your own

```powershell
klobuk plan new --from docs/idea.md --dry-run
dir .factory\plan
```

`.factory\plan` now has a folder with this plan. Open the file `prd.md` from that folder in Notepad
and read it. The questions for you have the headings `Q1`, `Q2` and so on. The ones with the line
`Blocks: yes` need an answer.

Write the answers in `docs\idea.md`, not in `prd.md`, because that file is made anew each time.
Commit and repeat the trial run:

```powershell
git add docs
git commit -m "docs: answer the questions of the plan"
klobuk plan new --from docs/idea.md --dry-run
```

When no blocking questions are left, create the tasks:

```powershell
klobuk plan new --from docs/idea.md
klobuk issue list
```

This command makes the plan again, so read the final `prd.md` too. If a new blocking question
appeared, correct the tasks in the next step.

#### Both paths: check the result

**What should happen:** the planner works for a few minutes. The terminal says when each step starts
and ends, and `klobuk tui` in a second terminal shows the same steps under PLANNING, marked `[x]` when
done. You get a requirements document and usually a few questions. After the run without `--dry-run` there is an
**epic**, a group of tasks from one idea, with the tasks `tet-2`, `tet-3` and so on in it.

**Something else happened**

- **A lot of questions**: the description was too general. Answer the blocking ones, you may skip the
  rest.
- **The plan stopped at a limit**: the message names the limit and the command that raises it. Raise
  it and make the plan again.
- **The tasks were created twice**: cancel the extra ones, each separately:
  `klobuk issue status tet-9 cancelled`.

### 5. Look through the tasks

This is the last cheap moment for changes. Changing a sentence in a task is almost free, changing
finished code is not. Every task has **criteria**, the list of things that tell you it is done, and a
**scope**, the files its agent may change.

A new task waits in the status `backlog`. It can start once it is `ready`. The command
`klobuk issue ready` makes every task `ready` whose earlier tasks are all done.

#### With a helper

Paste into Claude Code:

```text
Show me the tasks from Klobuk (klobuk issue list, then klobuk issue show
for each) as a simple table: number, what it creates, what it depends on, which
files it changes.

Also check, and tell me if:
- a task has no file scope, or its test file is missing from the scope,
- a criterion is vague and cannot be checked,
- something from docs/idea.md is not in any task,
- no task puts the parts together into a game you can play.

Suggest fixes and make them only after I approve. Note: --scope and --accept
in klobuk issue edit replace the whole list, they do not add to it.
At the end run klobuk issue ready, commit the .factory folder and show the
result of klobuk run plan.
```

#### On your own

Look at the list and then at each task in turn:

```powershell
klobuk issue list
klobuk issue show tet-2
```

- Does the task have a `scope`, with the test file in it?
- Can every criterion (listed under `acceptance`) be checked?
- Is everything from `docs/idea.md` in some task?
- Does one of the tasks put the parts together into a game you can play?

This is how you fix what is wrong. The first line adds a file to the scope, the second replaces
**all** the criteria of the task, the third says that `tet-4` waits for `tet-2`:

```powershell
klobuk issue scope add tet-2 "test/board.test.js"
klobuk issue edit tet-2 --accept "The board has 10 columns and 20 rows" --accept "A test checks a taken cell"
klobuk issue dep add tet-4 tet-2
```

At the end release the first tasks, save the list and see what will start first:

```powershell
klobuk issue ready
klobuk export
git add .factory
git commit -m "chore: add the task list"
klobuk run plan
```

#### Both paths: check the result

Tetris could be split like this:

| Task | What it creates | Waits for |
| --- | --- | --- |
| Board | A 10 by 20 grid, checking whether a cell is free | nothing |
| Pieces | Seven shapes, rotation, random order | nothing |
| Movement | Moving, rotating, falling, dropping | Board, Pieces |
| Rows and points | Clearing full rows, score, levels | Board |
| Screen | Drawing the board, the score panel, the look | Board, Pieces |
| Whole game | Controls, pause, game over, best score | all of them |

**What should happen:** `klobuk run plan` shows under `slots` which tasks start first, and under
`deferred` why others wait. You do not need to run `klobuk issue ready` again: the loop does it
itself.

### 6. Start the factory

The agents work inside Herdr. Open a **second** terminal, type `herdr`, and in the window that
appears type:

```powershell
cd C:\projects\tetris
klobuk tui --serve
```

The first command goes to the folder of the game, so use yours. The second opens the Klobuk window
and starts the loop, the part that hands out tasks.

Example screen, simplified:

```text
 klobuk · tetris · main · runtime ok · loop ok 3 s (dispatch, herdr) · workers 2/2 · queue 0
 [1] Now  [2] Board  [3] Agents  [4] Inbox  [5] Queue  [6] Log  [7] Config

 NEEDS YOU (0)
   Nothing needs you.

 RUNNING (2)
   ● tet-2   working   Board    $0.41 / $5   4 min
   ● tet-3   working   Pieces   $0.35 / $5   4 min

 UP NEXT (4)   tet-4, tet-5, tet-6 …
 DONE TODAY (0)   nothing closed yet today
```

- **NEEDS YOU**: things that wait for you. When it is empty you have nothing to do.
- **RUNNING**: who is working, what it has cost and how long it has taken.
- **UP NEXT**: what waits to start.
- **DONE TODAY**: what has joined the project today.

**What should happen:** after a moment the first tasks appear under RUNNING. A task goes through
`working` (writing), `verifying` (tests) and the review, and then lands in DONE TODAY.

**Something else happened**

- **Nothing starts**: look at the top line. If it says `loop not running` or `LOOP STOPPED`, press
  `S`.
- **The top line says `loop waiting for you`**: the loop is fine. Something under NEEDS YOU wants an
  answer.
- **The top line says `loop paused`**: Klobuk is waiting for your account limit to reset and will go
  on by itself.
- **You closed the window by accident**: the loop goes on. Open `herdr` and type `klobuk tui`.

### 7. Answer questions

An agent that does not know something asks instead of guessing. The question appears under NEEDS YOU.
Move to it with `j` and `k` and do what the table says.

| What you see | What it means | What to press |
| --- | --- | --- |
| `question` | The agent asks how something should work. | `a`, then the arrows and `Enter`. Press `t` to type your own answer. Where several options are allowed, `Space` ticks them. |
| `question` whose text starts with `SCOPE:` | The agent needs a file outside its task. | `a` and pick the grant, if the reason makes sense. |
| `permission request` | The agent wants to run something it has no standing permission for. | `a` to open it. Then `y` once, `s` until this run of the task ends, `n` to refuse with a reason. |
| A task went back for a fix | The tests or the reviewer found a mistake. | Nothing. The agent fixes it by itself. |

If you are away, a question stays open. You can answer it later and the agent goes on.

#### With a helper

Not sure what to answer? Paste into Claude Code:

```text
A question or a permission request is waiting for me in Klobuk. Find it
(klobuk issue inbox --peek and klobuk run permit), read the task it belongs to
with its comments (klobuk issue show with --dossier)
and explain in plain words what it is about, what happens with each answer and
what to choose. Do not answer for me.
```

#### On your own

Not sure what to answer? Read the whole task with its conversation, and the list of permission
requests:

```powershell
klobuk issue show tet-4 --dossier
klobuk run permit
```

#### Both paths: how to decide

- **A question about the game**: answer the way you want it to be. If it matters, add it to
  `docs/idea.md` later.
- **A request for a file (`SCOPE:`)**: agree when the file belongs to the game and fits the task.
  Refuse when another task is working on it.
- **A request for a command**: refuse when it deletes, installs or downloads something and you do not
  know why. In the reason write what to do instead.

> **Warning:** do not approve a command you do not understand. Refusing breaks nothing: the agent
> reads your reason and looks for another way.

### 8. Play and report mistakes

When all the tasks are done, try the game yourself. Tests cannot tell you whether it is pleasant to
play.

#### With a helper

Paste into Claude Code:

```text
Check in Klobuk that all the tasks have the status done.
Run node --test. Then run the game on my computer through a small server and give
me the address. Just opening index.html is not enough, because JavaScript modules
only work through a server.

From docs/idea.md make me a list of 8 things to check while I play.
Do not fix anything in the code.
```

#### On your own

Check that all the tasks have the status `done`, then run the tests and a small server. Just opening
`index.html` is not enough, because JavaScript modules only work through a server.

```powershell
klobuk issue list
node --test
npx --yes http-server . -p 8080 -c-1 -a 127.0.0.1
```

The game is at `http://127.0.0.1:8080`. Stop the server with Ctrl+C. Check:

- moving, rotating, falling faster and dropping with space,
- rotating right next to a wall,
- clearing one row and several at once,
- points as in the description,
- a higher level and faster falling after 10 rows,
- pause with P,
- game over and a new game with Enter,
- the best score after closing and opening the browser.

#### Report a mistake

Something works badly? Do not fix it in the code. Make a task of it and the loop will pick it up.

**With a helper**, paste into Claude Code:

```text
There is this problem in the game: [say what happened and what should happen].

Find the cause, but do not fix anything. Create a task in Klobuk
(klobuk issue create with --ready): a title, a description of the cause, criteria
that can be checked, including a test that would fail today, and the file scope
together with the test. Show me the task before you create it and ask for approval.
```

**On your own**, type:

```powershell
klobuk issue create --title "A full row at the right wall does not disappear" --body "When piece I completes the bottom row at the right wall, the row stays. It should disappear and the rows above it should fall." --scope "src/**" --scope "test/**" --accept "A full row disappears at the right wall too" --accept "A test repeats this mistake and fails without the fix" --ready
```

This is an example, so write your own title, description and criteria. Say what happened and what
should happen. `--scope` is the files the agent may change, and `--ready` lets the loop start right
away.

**What should happen:** the game works in the browser, and a mistake you report appears in Klobuk as
a new task.

### 9. Show the game to the world

GitHub Pages is a free home for simple sites. After this step anyone can play your game at an
ordinary web address.

> **Warning:** the whole repository becomes public, not only the game: the code, the task list with
> its comments, and the history of changes with your name and e-mail address.

#### With a helper

Paste into Claude Code:

```text
Publish this game on GitHub Pages.

1. Check that no task is in progress in Klobuk and commit the .factory folder.
2. Run klobuk export --strict. Also check the files and the git history for
   passwords, keys, e-mail addresses and private paths. Show me what you find.
3. Explain what will become public and ask for my approval. Send nothing
   without it.
4. The program gh is needed. If it is missing, offer to install it. If no account
   is signed in, ask me to type gh auth login in a terminal. Do not ask me for
   a password or a token.
5. After I approve, create the public repository tetris, push the branch main and
   turn on GitHub Pages from the branch main, main folder.
6. Wait until the site works, check it and give me the address.
```

#### On your own

Check what will become public. The first command looks for e-mail addresses and passwords in the task
list, the second shows the name and address of every commit:

```powershell
klobuk export --strict
git log --format="%an %ae"
```

Look through the files of the project too: there should be no passwords, keys or private paths in
them. When all is well, save the task list and install `gh`, the GitHub program for the terminal. If
`git commit` says there is nothing to commit, go on.

```powershell
git add .factory
git commit -m "chore: update the task list"
winget install -e --id GitHub.cli
```

Open a new terminal in the folder of the game, sign in and send the project. The last line creates a
public repository:

```powershell
gh auth login
gh repo create tetris --public --source . --push
```

On the page of the repository go to Settings, Pages, choose Deploy from a branch, the branch `main`,
the folder `/ (root)`, and press Save.

#### Both paths: check the result

**What should happen:** after a few minutes the game works at an address like
`https://your-name.github.io/tetris/`.

### 10. Add something new

You develop the game further in the same way: one wish, one task. For example, a preview of the next
piece.

#### With a helper

Paste into Claude Code:

```text
I want to add a preview of the next piece, next to the board, under the score.

Read the code and suggest one task for Klobuk: a title, a description, criteria
that can be checked and the file scope together with the tests. Ask me about
anything unclear. After I approve, create it (klobuk issue create with --ready).
Do not write code.
```

When the task is done and you like the game, send the new version. Paste:

```text
The tasks are done. Run node --test and klobuk export --strict, commit the
.factory folder and show me which changes will go to GitHub. After I approve, push
the branch main and check that the site with the game was updated.
```

#### On your own

```powershell
klobuk issue create --title "Preview of the next piece" --body "Next to the board, under the score, you see the piece that comes next." --scope "src/**" --scope "test/**" --scope "index.html" --accept "The preview shows the piece that really comes next" --accept "The preview changes with every new piece" --accept "A test checks both" --ready
```

When the task is done and you like the game, send the new version:

```powershell
node --test
klobuk export --strict
git add .factory
git commit -m "chore: update the task list"
git log --oneline origin/main..main
git push origin main
```

The line before the last shows which changes will go to GitHub. The site updates after a few minutes.

#### Both paths: end of the day

Press `X` in the Klobuk window to stop the loop. It asks why; `Enter` accepts the text shown. While
agents work, it first asks you to confirm with `y`. Then press `q` to close the window. Next time
type `klobuk tui --serve` in Herdr. Klobuk remembers where it stopped.

## What else you can use Klobuk for

### I already have a project and want to add Klobuk to it

#### With a helper

Paste into Claude Code:

```text
Add Klobuk to this existing project. Read the README at
https://github.com/numikel/klobuk (the parts "Get started" and "Configuration").

1. Check which commands CI runs here: formatting, lint, tests. Run them and tell
   me whether they pass today.
2. Run klobuk repo init with a short prefix that you suggest to me.
3. In .factory/config.toml set those commands as [[gate]], in the form that only
   checks and fixes nothing. Add them to allowed_tools. Put the dependency file
   and the lock file in hotspots.
4. Remember that every agent works in its own copy of the repository. Tell me
   whether dependencies have to be installed there and how we will solve it.
   On Windows write npm as npm.cmd.
5. Run klobuk repo doctor and show me the changes. Commit after I approve.
```

#### On your own

Type the commands below in the folder of the project. Replace `abc` with a short name of the project,
which will start the task numbers.

```powershell
klobuk repo init --prefix abc
notepad .factory\config.toml
```

Check that `default_branch` in the part `[repo]` names your main branch. At the end of the file add
the gates: the same commands that check the project in CI (the automatic checks on a server), in the
form that fixes nothing. An example for a Node.js project:

```text
[[gate]]
name = "lint"
cmd = ["npm.cmd", "run", "lint"]
timeout_s = 300

[[gate]]
name = "test"
cmd = ["npm.cmd", "test"]
timeout_s = 600
```

Add the same commands to `allowed_tools`, for example `"Bash(npm *)"`, and the dependency file and
the lock file to `hotspots`. Every agent works in its own copy of the repository, which has no
`node_modules` folder. If the project needs it, add a gate with `npm.cmd ci` at the beginning.

A project with two separate parts, for example a server and a web page, can run each gate only for
its own part. Add `paths` to the gate:

```text
[[gate]]
name = "web-test"
cmd = ["npm.cmd", "--prefix", "web", "test"]
paths = ["web/**", "api/schemas/**"]
```

This gate runs only when a task changed a file in `web` or in `api/schemas`. Otherwise the Queue
window marks it `[-]` `skipped`. When one part changes data the other part uses, name those files in
both gates. Then type `klobuk config set merge.verify_main_after true`, so that all the gates still run
together after each change joins the project. There is a fuller example in the
[README](../README.md#gates-that-run-only-for-some-files).

```powershell
klobuk repo doctor
git add .factory .gitignore
git commit -m "chore: add klobuk"
```

### I want to update Klobuk

Klobuk does not update itself. It tells you when a newer version is out, with a line such as
`new release 1.2.3: …` in the Klobuk window and in `klobuk repo doctor`: see
[Update check](https://github.com/numikel/klobuk#update-check).

Before you update, wait until the agents finish, then press `X` and `q` in the Klobuk window. Windows
does not let you replace a program that is running. Your tasks and settings stay, because they are in
the folder of the project.

#### With a helper

Paste into Claude Code:

```text
Update Klobuk on this computer to the latest release:
https://github.com/numikel/klobuk/releases/latest

1. Compare my version (klobuk --version) with the latest and sum up the changes.
2. Check that no Klobuk is running. If one is, ask me to close it and do not stop
   anything yourself.
3. Check where my Klobuk comes from: the ZIP file or cargo. Update it the same way,
   after I approve. For the ZIP file compare the SHA-256 sum with SHA256SUMS.
4. Show me klobuk --version and the result of klobuk repo doctor in my project.
```

#### On your own

Download the new ZIP, check its sum as in step 1 and replace the file `klobuk.exe` in `C:\klobuk`. If
you have Klobuk from cargo, type `cargo install klobuk` instead. Then check in the folder of the
project:

```powershell
klobuk --version
klobuk repo doctor
```

### I already have a plan or a list of tasks

Klobuk reads plans with headings like `### Task 1: Title`, and `tasks.md` files from the spec-kit
tool.

#### With a helper

Paste into Claude Code:

```text
I have a plan in the file [path]. Do a trial run of how Klobuk understands it:
klobuk plan import [path] --dry-run
Show me the tasks, dependencies and file scopes. If something is missing, suggest
fixes in the plan. After I approve, run the same without --dry-run.
```

#### On your own

The first line is a trial run. Fix the plan if tasks, dependencies or scopes are missing, and only
then type the second.

```powershell
klobuk plan import docs/plan.md --dry-run
klobuk plan import docs/plan.md
```

### I want to fix one small thing

#### With a helper

Paste into Claude Code:

```text
I want one small change: [describe it]. Find the places in the code it touches
and suggest one task for Klobuk with criteria that can be checked and a file scope
together with the tests. After I approve, create it with --ready.
```

#### On your own

```powershell
klobuk issue create --title "What should change" --body "How it is now and how it should be." --scope "src/**" --scope "test/**" --accept "How I will know it is done" --ready
```

### I want to leave it working overnight

Answer all the questions first. An agent that asks at night waits for you, while other tasks go on if
they can. Make sure the computer stays awake: turn off sleep mode, or turn on this setting. It works
on Windows while the computer is on the charger or mains power.

```powershell
klobuk config set serve.keep_awake true
```

A laptop that may lose its charger can be told to start nothing new on a low battery. With the command
below the loop, on battery below 30%, starts no agent, gate or review, finishes what is under way, shows
`waiting for the charger` and goes on by itself when the charger is back. This works on Windows only; on
Linux and macOS the setting does nothing.

```powershell
klobuk config set serve.min_battery_percent 30
```

If another loop already runs in this project, stop it first with `X`. Then type in Herdr:

```powershell
klobuk serve --dispatch --until-done
```

The loop ends by itself when all the tasks are done. It also ends when no answer of yours could move
the rest, and prints the reason. In the morning:

#### With a helper

Paste into Claude Code:

```text
Sum up the night in Klobuk for me: what is done, what waits for me and why, what
the work cost (klobuk issue list, klobuk run list, klobuk cost). Start with what
I have to do. Do not change anything.
```

#### On your own

```powershell
klobuk issue list
klobuk run list
klobuk issue inbox --peek
klobuk cost
```

### I want changes to go through pull requests on GitHub

A pull request is a proposed change shown on GitHub before it joins the project.

#### With a helper

Paste into Claude Code:

```text
Switch Klobuk in this project to merging through pull requests: read
"GitHub integration" in the README at https://github.com/numikel/klobuk, set
merge.target to github, run klobuk repo doctor and explain what will change.
Ask me before you send anything to GitHub.
```

#### On your own

The project must already be on GitHub, with `gh auth login` done. From then on Klobuk sends the
branches and opens pull requests by itself.

```powershell
klobuk config set merge.target github
klobuk repo doctor
```

## When something stops

### With a helper

This one prompt is enough in most cases. Paste into Claude Code:

```text
Klobuk in this project is not moving forward or shows an error. Check:
klobuk repo doctor, klobuk run list, klobuk merge list, klobuk run plan
and klobuk issue inbox --peek.

Explain in plain words what happened and what you suggest. Ask me before you
change anything. Do not delete folders in .worktrees, do not discard changes in
git, do not turn off tests or the review, and do not use --force.
```

### On your own

Start with these commands. They tell you in turn: whether the settings are right, what the agents are
doing, what waits to be merged, why tasks wait and who is asking for something.

```powershell
klobuk repo doctor
klobuk run list
klobuk merge list
klobuk run plan
klobuk issue inbox --peek
```

### Both paths

> **Warning:** do not delete folders in `.worktrees`, do not discard changes in git and do not use
> `--force` until you know what you would lose.

To **merge** is to join the change of a task into the project.

| What you see | What it means | What to do |
| --- | --- | --- |
| `loop not running` or `LOOP STOPPED` | Nobody is handing out tasks. | Press `S`. |
| `loop paused` | Your Claude account reached its limit. | Nothing. Work goes on after the reset. |
| `stalled` | The agent went quiet without finishing the task. | Press `a`, then `t`, type "continue" and press `Enter`. |
| The computer restarted | The windows of the agents closed. | Type `herdr`, then `klobuk tui --serve`. Klobuk picks the work up. |

For the rows below, **with a helper** use the column "With a helper", **on your own** the column "On
your own". The folder `.worktrees/tet-4` holds the copy of the project in which task `tet-4` is done.

| What you see | What it means | With a helper | On your own |
| --- | --- | --- | --- |
| `over_budget` | The agent used up its cost limit and stands still. | Ask the helper whether to raise the limit or split the task. | Raise the limit of this task, for example to 8 USD: press `b`, clear the old number with `Ctrl+U`, type 8 and press `Enter`. Or type `klobuk run budget tet-4 8`. |
| `merge failed` | The tests failed after joining with the rest, and the rounds of fixes ran out, or the reviewer could not be run. | Paste the prompt above. | See the reason: `klobuk merge history tet-4`. Fix the code in `.worktrees/tet-4`, commit there and type `klobuk merge retry tet-4`. |
| `merge blocked` | Two changes touched the same place and the agent could not sort it out. | Paste the prompt above. | In `.worktrees/tet-4` type `git rebase main`, fix the files it names, then `git add` them and `git rebase --continue`. At the end, in the folder of the game: `klobuk merge retry tet-4`. |
| `e extra round` | The reviewer rejected the change as many times as allowed. | Read the findings: Board, the task, `v`. Then give one more round, as below, or make the task more precise. | The same. |
| `main has uncommitted changes` | An approved change is waiting, because the project has changes that are not committed. | Ask the helper to commit or undo them. | See them: `git status`. Commit them or put them aside: `git stash`. |

### Allow one more round of review

When the reviewer has rejected a change as many times as the limit allows, Klobuk stops and waits for
you. The Now view shows `e extra round`, and under it how the round would count, for example
`round 4 of 3+1`. The example is about task `tet-4`:

1. **Read the findings.** Press `2` (Board), select the task, press `v`. If the findings are small
   and concrete, another round makes sense. If new ones keep coming, it is better to simplify or
   split the task.
2. **Give one more round.** Press `1` (Now), select the row of the task, press `e`, then `y`. Klobuk
   sends the findings back to the agent. The rest happens by itself: the fixes, the tests and a new
   review. The limit of the other tasks does not change, and there is nothing to put back.

The same from the terminal, in the folder of the project:

```powershell
klobuk merge extra-round tet-4
```

If Klobuk says that the round is kept but the findings were not sent, do what the rest of the
message says. You do not get the round a second time, and you do not lose it:

- **The agent is still working.** Wait until it has finished, and do not edit its folder meanwhile. If
  the task is then still failed, type `klobuk merge retry tet-4`.
- **The agent cannot be reached.** Fix the findings in `.worktrees/tet-4`, commit there and type
  `klobuk merge retry tet-4`.

> **Warning:** do not retry the merge before the findings are fixed: not with `klobuk merge retry`,
> not with `r` in the Queue view, not with `r` on the merge row in the Now view and not with `v` in
> the Inbox. Each of them sends the same unfixed code to the reviewer, and the round is wasted.

## The most useful keys in the Klobuk window

| Key | What it does |
| --- | --- |
| `1` to `7` | Views: Now, Board (the tasks), Agents, Inbox (messages), Queue (changes waiting to be merged), Log, Config (settings) |
| `j` `k`, `Enter` | Move down and up, open the details |
| `a` | Answer a question or open a permission request |
| `y` `s` `n` | In an open permission request: once, until this run of the task ends, refuse |
| `v` | On the Board: the review of the selected task; again shows the one before |
| `e` | In Now, Queue or Inbox: one more round of review for a task that used them all |
| `f` | Go to the agent's window and watch it work |
| `S` `X` | Start and stop the loop |
| `?` | All the keys |
| `q` | Close the window. The loop goes on |

The reviewer leaves marks next to the criteria of a task: `[x]` met, `[!]` not met, `[-]` not run by
the reviewer (the reason is below it), `[ ]` not settled yet.

## What Klobuk guards and what it does not

- **An agent does not merge its own work.** A change joins the project only after the gates and, if
  you turn it on, a review.
- **An agent changes only the files in its scope.** Klobuk checks this twice.
- **An agent does not read secrets.** The default settings block `.env` files and `secrets` folders.
  Do not write passwords or keys in descriptions, tasks and answers.
- **This is not a sealed sandbox.** The agents run on your computer, on your account. Rules and your
  approvals hold them back.
- **Tests guard only what they check.** Always look at the result yourself before you publish.
- **Your project does not go online without you** until you turn on work through GitHub. The content
  of the project does of course go to Claude, because Claude writes the code.
- **What Klobuk itself sends.** Once a day it asks GitHub for the newest version, with nothing about
  you or your project ([Update check](https://github.com/numikel/klobuk#update-check)). Reports about
  its work, called telemetry, are off unless you turn them on
  ([Telemetry](https://github.com/numikel/klobuk/blob/main/docs/OPENTELEMETRY.md)).

## Glossary

| Word | Meaning |
| --- | --- |
| Agent, worker | A Claude Code that does one task. |
| Prompt | A text you give to an AI. |
| Terminal | A window where you type commands. |
| Repository | The project folder together with its history of changes. |
| Commit | A saved point in the history of the project. |
| The branch `main` | The main, checked version of the project. |
| Merge | Joining the change of a task into the project. |
| Epic | A group of tasks from one idea. |
| Scope | The files an agent may change in a task. |
| Criteria | The list of things that tell you a task is done. |
| Gate | A command that checks something, for example the tests. |
| Reviewer | A second agent that reads the change and edits nothing. |
| Loop | The part of Klobuk that hands out tasks and merges the results. |
| Herdr | The program with the windows in which the agents work. |
| PRD | The requirements document the planner writes from your description. |

All commands and settings are described in full in the
[Klobuk README](https://github.com/numikel/klobuk).
