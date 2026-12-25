# Telemetry

Klobuk can send data about the factory to a monitoring tool you choose, over OpenTelemetry. This
page explains what that gives you, how to turn it on, what is never sent and how to connect the most
common receivers.

Telemetry needs **Klobuk 0.4.0 or newer** (`klobuk --version`).

- [Logs, metrics and traces](#logs-metrics-and-traces)
- [Turning it on](#turning-it-on)
- [What is never sent](#what-is-never-sent)
- [What is sent](#what-is-sent)
- [Cost: which number to add up](#cost-which-number-to-add-up)
- [Try it: the example in containers](#try-it-the-example-in-containers)
- [Prometheus and Grafana](#prometheus-and-grafana)
- [Loki (logs)](#loki-logs)
- [Tempo or Jaeger (traces)](#tempo-or-jaeger-traces)
- [Langfuse Cloud (traces)](#langfuse-cloud-traces)
- [Any other OTLP receiver](#any-other-otlp-receiver)

## Logs, metrics and traces

[OpenTelemetry](https://opentelemetry.io/docs/what-is-opentelemetry/) is a common format for data a
program reports about itself. Its transport is called OTLP. A program that speaks it can send to any
receiver that speaks it. There are three kinds of data:

| Kind | In plain words | In Klobuk | Answers |
|---|---|---|---|
| **Logs** | a diary: one line for each thing that happened | each event of the store and each message of the loop | what happened, and when |
| **Metrics** | counters and gauges: numbers over time | cost, run and gate durations, queue size, used limits | how much, how often, is it getting worse |
| **Traces** | a timeline of one piece of work, split into steps called spans | one trace for each worker run: work, waiting for you, gates, review, merge | where the time of this task went |

A receiver often takes only one or two of the kinds. Each section below says which.

## Turning it on

Telemetry has two halves: a switch in the config of the repository, and the address of the receiver in
the environment of the loop.

**1. The switch.** It is off by default.

```sh
klobuk config set telemetry.enabled true
```

This writes the `[telemetry]` section of `.factory/config.toml`:

```toml
[telemetry]
enabled = true
include_content = false  # also send the texts of events and messages, filtered
workers = false          # also turn on Claude Code's telemetry in worker and reviewer sessions
```

**2. The address.** It comes from the standard `OTEL_EXPORTER_OTLP_*` variables only, never from
`config.toml`, which is committed. A key of a receiver goes there too.

| Variable | Meaning |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | base address for all three kinds; `/v1/logs`, `/v1/metrics` and `/v1/traces` are added to it |
| `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`, `..._METRICS_ENDPOINT`, `..._TRACES_ENDPOINT` | the address of one kind, **used word for word**: write the full path |
| `OTEL_EXPORTER_OTLP_HEADERS` (and `..._<KIND>_HEADERS`) | headers as `name=value,name2=value2`; this is where a key goes |
| `OTEL_EXPORTER_OTLP_PROTOCOL` (and `..._<KIND>_PROTOCOL`) | `http/protobuf` (default) or `http/json`; gRPC is not spoken |
| `OTEL_EXPORTER_OTLP_TIMEOUT` | how long one send may take, in milliseconds |
| `OTEL_METRIC_EXPORT_INTERVAL` | how often metrics are sent, in milliseconds (default 60000) |
| `OTEL_LOGS_EXPORTER=none`, `OTEL_METRICS_EXPORTER=none`, `OTEL_TRACES_EXPORTER=none` | turn one kind off |
| `OTEL_SDK_DISABLED=true` | turn everything off |

A kind of data goes out only when a variable names its address. The default local address of
OpenTelemetry is never used.

In bash (Linux, macOS, Git Bash):

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 klobuk serve --dispatch
```

In PowerShell:

```powershell
$env:OTEL_EXPORTER_OTLP_ENDPOINT = "http://localhost:4318"
klobuk serve --dispatch
```

**3. Check.** `klobuk repo doctor`, run in the same shell, says which kinds are on, the host each goes
to and when the receiver last took it. Only the host is shown, never a key.

Only `klobuk serve` sends the data of the loop. A switch changed while the loop runs takes effect on
its next tick; variables are read when the loop starts. A receiver that is down or slow does not hold
up the loop: it warns once and goes on. Stopping the loop waits at most 5 seconds for what is still to
be sent. The first start with telemetry on begins at the current event, so history is not sent. Logs the
receiver did not take are sent again, so a line can arrive twice. What it refuses for what it holds
(HTTP 400, 413 or 422) is left behind with a warning. Switching telemetry off forgets the position.

To stop sending: `klobuk config set telemetry.enabled false`, or start the loop without the variables.

### Who gets the key

A key of a receiver is what the header, client key and client certificate variables hold:
`OTEL_EXPORTER_OTLP_HEADERS`, `..._CLIENT_KEY`, `..._CLIENT_CERTIFICATE` and the same for one kind
(`OTEL_EXPORTER_OTLP_<KIND>_HEADERS` and so on).

| Program | What it gets |
|---|---|
| `klobuk serve`, and the one tick the TUI runs with `t` | everything: it sends the data |
| a loop started from the TUI with `S` | the environment of the Herdr server, in whose pane it runs, not that of the TUI: set the variables where Herdr starts |
| gates (verification, merge queue, `main`) | **no `OTEL_*` variable at all** |
| worker and reviewer sessions | no key, whether `workers` is on or off: the key variables of their pane are set to nothing. With `workers` off, an `env` in your own Claude Code settings still applies over that, so a key for your own Claude Code telemetry belongs there, not in the environment of Herdr |
| what Klobuk starts besides: git and so its hooks, `gh`, the `herdr` command, the planner, the `/usage` probe, `[notify] command`, the checks of `repo doctor` | no key; the other variables, the addresses included |

An address that carries a key itself (a user and password, a token in the query or path) is not
recognised as one, so only gates, and the sessions while `workers` is on, are kept from it. Put keys into
the header variables.

A gate runs code a worker has just written, such as tests and build scripts, so it starts without the
`OTEL_*` variables of the loop. A project whose own tests need one sets it in the command of the gate,
here with a value made up for the tests:

```toml
[[gate]]
name = "test"
shell = "sh"   # in PowerShell: shell = "pwsh" and cmd = ["$env:OTEL_EXPORTER_OTLP_HEADERS='x-key=test';", "cargo", "test"]
cmd = ["OTEL_EXPORTER_OTLP_HEADERS=x-key=test", "cargo", "test"]
```

`config.toml` is committed: never write a real key there.

### Worker and reviewer sessions

With `klobuk config set telemetry.workers true` as well, every session started from then on sends
Claude Code's own [metrics and events](https://code.claude.com/docs/en/monitoring-usage) (tokens,
cost, tools used). Traces stay off. Events arrive as logs. The sessions send to the address the
`OTEL_EXPORTER_OTLP_*` variables of the loop name for metrics and logs, with the resource attributes
`klobuk.issue` (of a reviewer: the reviewed issue), `klobuk.run`, `klobuk.run.attempt`, `klobuk.role`
(`worker` or `reviewer`) and `vcs.repository.name`, after those of your own `OTEL_RESOURCE_ATTRIBUTES`.

An agent can read the environment of its session, so **no key of a receiver goes there**: the header
and client key variables are set to nothing. An address with a user, password, query or fragment is not
passed on, and neither is one of another computer with a path other than `/v1/metrics` or `/v1/logs`,
since such a path can be a token. If your receiver needs a key, point the sessions at a Collector on
your computer that adds it:

```sh
export OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=http://localhost:4318/v1/metrics
export OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=http://localhost:4318/v1/logs
```

With `workers = true`, `klobuk repo doctor` says where the sessions send and warns when that address
needs a key. Sessions of a real agent were not part of the runs this page was checked with.

## What is never sent

- With `include_content = false` (the default) **no text somebody wrote leaves your computer**: no
  issue titles or descriptions, comments, questions or answers, prompts, file contents, paths, commands
  or their output. An event carries only the fields listed for its kind (numbers, names from fixed
  sets or from the config, ids, commits), and a message of the loop only its level, issue and run.
- The actor of an event is never sent.
- Metrics carry no issue number and no text.
- Prompts, answers, tool input and tool output of worker and reviewer sessions are not sent, whatever
  `include_content` says.
- Keys and addresses of the receiver are never written into `config.toml`, and errors of the exporter
  are not printed, because they can quote them.

With `include_content = true`, some texts are added after home paths are rewritten to `~` and the
watched words of the [private file](https://github.com/numikel/klobuk#what-the-export-keeps-out-of-git)
are replaced. When that file cannot be read, the texts stay in. The added texts are: the title of a new
issue, the reason of a change of state, the file a hook denied or a send-back names, the causes of failed
reviews, the unread line of a verdict, the headline of a fix, the last message of a stopped session, the
result of the gates, the text of each message of the loop, and in a trace the issue title and the reason
the run ended. The filter is not a guarantee: leave this off if the texts must not leave.

Claude Code adds attributes of its own to what sessions send, among them your account's, such as the
e-mail address. The Collector of the [example](#try-it-the-example-in-containers) drops them.

## What is sent

Every record has `service.name=klobuk`, `service.version`, `service.instance.id` (new at each start of
the loop) and `vcs.repository.name`, the name of the repository's directory.

### Metrics

| Name | Type | Unit | Labels | Meaning |
|---|---|---|---|---|
| `klobuk.run.cost` | counter | USD | `role`, `result` | cost of the runs that ended |
| `klobuk.run.duration` | histogram | s | `role`, `result` | time from start to end of a run |
| `klobuk.gate.duration` | histogram | s | `gate`, `stage`, `result` | time of each gate that ran |
| `klobuk.review.verdicts` | counter | | `verdict` | verdicts of the reviewer |
| `klobuk.workers.active` | gauge | | | runs of workers and reviewers that are starting, working, finishing or being verified |
| `klobuk.queue.size` | gauge | | | items of the merge queue on their way |
| `klobuk.waiting_for_owner` | gauge | | | things that wait for you |
| `klobuk.limit.used` | gauge | % | `window` | used part of a usage window of the account |

`role` is `worker` or `reviewer`; `result` of a run is its final state (`succeeded`, `failed`,
`aborted`), of a gate `pass` or `fail`; `stage` is `verify`, `merge` or `main`; `verdict` is `approve`
or `changes`; `window` is `five_hour` or `weekly`. A run that is sent back and ends again is counted
once in `klobuk.run.duration`, with the time to its first end; its later cost is added to
`klobuk.run.cost`. A counter or histogram appears only after something happened, and
`klobuk.limit.used` only while Klobuk has a reading of the usage limits.

Despite its name, `klobuk.workers.active` counts reviewers as well as workers, so it can be higher than
`[worker] max_parallel`. A run that is blocked, stalled or over its budget is not counted.

### Traces

One trace for each worker run. The root span is `run`; under it `work`, `waiting for owner`,
`gate <name>`, `review` and `merge`, with the times of the stored events. Work and waits are sent when
the run succeeds, fails or is aborted; a gate, a review and a turn in the merge queue when it is over.
The root is sent when the run is merged, skipped, failed, aborted or replaced by a new attempt, so a
run that is still going has none. The ids come from the run and its events: a restarted loop adds to
the same trace.

| Attribute | On | Meaning |
|---|---|---|
| `session.id` | every span | repository directory and issue, such as `my-project/asf-12` |
| `klobuk.issue`, `klobuk.run`, `klobuk.run.attempt` | every span | which run |
| `langfuse.trace.name` | every span | the name Langfuse shows, such as `asf-12 run 1` |
| `klobuk.run.outcome` | `run` | `merged`, `skipped`, `failed`, `aborted`, `lost` or `superseded` |
| `klobuk.content.title`, `klobuk.content.reason` | `run` | only with `include_content` |
| `langfuse.observation.type=generation` | `work`, `review` | marks a model's work |
| `gen_ai.request.model` | `work`, `review` | model in the config when the span is sent (none for `work` when `[worker] model` is unset) |
| `gen_ai.usage.cost` | `work`, `review` | cost in USD; a loop that reads two ends of a run at once puts its whole cost on the work before the first |
| `klobuk.wait` | `waiting for owner` | `blocked`, `stalled`, `over_budget` or `permission` |
| `klobuk.review.round` | `review` | the review round |
| `klobuk.gate.name`, `klobuk.gate.stage`, `klobuk.gate.result` | `gate <name>` | which gate, where and whether it passed |
| `klobuk.merge.outcome` | `merge` | `merged`, `failed`, `blocked` or `skipped` |

### Logs

One record for each event of the store and for each message of the loop, whatever `--log-format` is.
The body of an event is its kind (such as `run.state`), and the record has:

- `klobuk.event.kind` and `klobuk.event.seq`, the number of the event in the store;
- `klobuk.issue` and `klobuk.run` where the event has them;
- `klobuk.field.<name>` for the fields listed for its kind, the same as in
  [`klobuk serve --log-format json`](https://github.com/numikel/klobuk#the-output-of-the-loop);
- `klobuk.content.<name>` only with `include_content`.

A message has its severity, `klobuk.issue` and `klobuk.run`, and a body only with `include_content`.

## Cost: which number to add up

Klobuk and Claude Code both report the cost of the same session, so **never add one to the other**.

**In sums use Klobuk's:** `klobuk.run.cost` (or `gen_ai.usage.cost` on spans, the same money split over
the spans of a run). It has one total for each run that ended, of workers and reviewers, also with
`workers = false`. Claude Code's `claude_code.cost.usage` is for looking inside sessions, for example
which model or which tools cost the most. On a subscription both are an equivalent at list prices, not
a bill.

## Try it: the example in containers

[`examples/telemetry/`](../examples/telemetry) starts an OpenTelemetry Collector, Prometheus and
Grafana with one ready dashboard. Prometheus takes metrics only, so the Collector receives all three
kinds, passes the metrics on to Prometheus and only counts the logs and traces on its own output.
Ports are open on this computer only (`127.0.0.1`), and there is no password: Grafana gives read-only
access without a login.

You need [Docker](https://docs.docker.com/get-started/get-docker/) with Compose and a copy of the
repository:

```sh
git clone --depth 1 https://github.com/numikel/klobuk.git
docker compose -f klobuk/examples/telemetry/compose.yaml up -d
```

Open <http://localhost:3000>: the dashboard **Klobuk** is the home page. It is empty until a loop sends. The panels of the
present state (agents at work, merge queue, waits, usage limits) show only what a loop sent in the last
90 seconds, so they empty soon after a loop stops; the panels that add up over the time range keep their
numbers.

### A fake loop, no agent and no cost

With `runtime = "fake"` Klobuk starts no agent and you play the worker's part yourself. It needs no
Herdr and no agent, and no model is asked, so it spends nothing. Run these in a new, empty folder, in bash (Git Bash on
Windows).

```sh
mkdir klobuk-demo && cd klobuk-demo
git init -b main
git commit --allow-empty -m "init"
klobuk repo init
sed -i.bak 's/^runtime = "herdr"/runtime = "fake"/' .factory/config.toml && rm .factory/config.toml.bak
cat >> .factory/config.toml <<'TOML'

[[gate]]
name = "check"
cmd = ["git", "diff", "--check", "HEAD"]
TOML
klobuk config set telemetry.enabled true
git add -A
git commit -m "chore: set up klobuk"
klobuk issue create --title "Paint the fence" --scope "fence.txt" --ready
klobuk issue create --title "Oil the gate" --scope "gate.txt" --ready
```

Start the loop and leave it running:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_METRIC_EXPORT_INTERVAL=5000
klobuk serve --dispatch --interval 2
```

In a second terminal, in `klobuk-demo`, do the worker's part for the first task, and add a third task
with a question for you:

```sh
cd .worktrees/kb-1
echo "white" > fence.txt
git add fence.txt
git commit -m "feat: paint the fence"
echo "# done" > .factory/runs/kb-1/report.md
klobuk issue finish kb-1 --report .factory/runs/kb-1/report.md
cd ../..
klobuk issue create --title "Choose the paint"
klobuk issue comment kb-3 --type QUESTION --to human --body "Which colour?"
```

Within about a minute the dashboard shows one run that ended, its gate duration, one agent at work (the
second task) and one thing waiting for you. **Cost stays empty in a fake loop** (there is no model to
pay), and so do the review verdicts (no reviewer runs here). The usage limits show only when Claude Code
is installed: the loop then asks `claude -p /usage`, which makes no model request.

To see that the logs and traces arrived, read the Collector's output:

```sh
docker compose -f klobuk/examples/telemetry/compose.yaml logs collector
```

Run that in the folder where you cloned `klobuk`. Lines with `"otelcol.signal": "logs"` and
`"log records"` or `"traces"` and `"spans"` show what came in. Stop the loop with `Ctrl+C`.

### Stopping and removing the example

```sh
docker compose -f klobuk/examples/telemetry/compose.yaml stop      # keeps the data
docker compose -f klobuk/examples/telemetry/compose.yaml down      # removes the containers, keeps the metrics
docker compose -f klobuk/examples/telemetry/compose.yaml down -v   # removes the containers and the metrics
```

Delete the `klobuk-demo` folder when you are done. The images stay in Docker until you remove them
(`docker image rm`).

## Prometheus and Grafana

Takes: **metrics only**. No key is needed for a local Prometheus.

### With the example

Run [the example](#try-it-the-example-in-containers) and set, for your own repository:

```sh
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
klobuk serve --dispatch
```

*Run:* yes, with the fake loop above.

### With your own Prometheus and Grafana

Start Prometheus with `--web.enable-otlp-receiver`
([docs](https://prometheus.io/docs/guides/opentelemetry/)). It takes OTLP on
`/api/v1/otlp/v1/metrics`. Name the metrics address only, so that logs and traces are not sent to it:

```sh
export OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=http://localhost:9090/api/v1/otlp/v1/metrics
klobuk serve --dispatch
```

The variable is used word for word, so the full path is needed. To have the repository as a label, add
this to `prometheus.yml`:

```yaml
otlp:
  promote_resource_attributes: [service.name, service.instance.id, vcs.repository.name]
```

Sessions (`workers = true`) send their counters as deltas, which Prometheus refuses by default, and a
variable in the shell of the loop does not change that: a session gets only the variables Klobuk passes
to it. With `workers = true` use the Collector of the example, which turns the deltas into totals.

In Grafana add a Prometheus data source, then import
[`klobuk.json`](../examples/telemetry/grafana/dashboards/klobuk.json) (Dashboards → New → Import) and
pick the data source at the top of the dashboard.

*Check that data arrives:* open <http://localhost:9090>, query `klobuk_workers_active`. Prometheus
turns `klobuk.run.cost` into `klobuk_run_cost_USD_total`, a histogram into `..._seconds_count`, `_sum`
and `_bucket`, and `klobuk.limit.used` into `klobuk_limit_used_percent`. Gauges show up after at most
`OTEL_METRIC_EXPORT_INTERVAL` (60 seconds by default). Keep it below 90 seconds, or the dashboard's
panels of the present state stay empty between two sends.

*Run:* yes, against Prometheus 3.17 in a single container, not a native install. Importing the
dashboard into your own Grafana was not run.

## Loki (logs)

Takes: **logs only**. Loki takes OTLP on `/otlp` ([docs](https://grafana.com/docs/loki/latest/send-data/otel/)).
To try it locally:

```sh
docker run -d --name klobuk-loki -p 127.0.0.1:3100:3100 grafana/loki:3.7.11
export OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=http://localhost:3100/otlp/v1/logs
klobuk serve --dispatch
```

A local Loki needs no key. A hosted one usually takes basic authentication, which goes into
`OTEL_EXPORTER_OTLP_LOGS_HEADERS` as `Authorization=Basic <base64 of user:password>`, in the
environment only.

*Check that data arrives* (also possible in Grafana's Explore view with a Loki data source):

```sh
curl -G http://localhost:3100/loki/api/v1/query_range --data-urlencode 'query={service_name="klobuk"}'
```

Loki writes the dots of attribute names as underscores: `klobuk_event_kind`.

*Run:* yes, Loki 3.7.11 in a container. Remove it with `docker rm -f -v klobuk-loki`.

## Tempo or Jaeger (traces)

Takes: **traces only**. No key is needed for a local one.

### Jaeger

([docs](https://www.jaegertracing.io/docs/latest/getting-started/)) Its OTLP port is 4318 inside the
container; here it is published as 4320, so that it does not collide with the Collector of the example:

```sh
docker run -d --name klobuk-jaeger -p 127.0.0.1:16686:16686 -p 127.0.0.1:4320:4318 cr.jaegertracing.io/jaegertracing/jaeger:2.23.0
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://localhost:4320/v1/traces
klobuk serve --dispatch
```

*Check that data arrives:* open <http://localhost:16686>, choose the service `klobuk` and search. A
trace appears once a run is over. Remove it with `docker rm -f -v klobuk-jaeger`.

*Run:* yes, Jaeger 2.23.0.

### Tempo

([docs](https://grafana.com/docs/tempo/latest/api_docs/pushing-spans-with-http/)) Tempo takes OTLP over
HTTP on port 4318 of its distributor:

```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://localhost:4318/v1/traces
```

For a hosted Tempo, take the OTLP address and key from its console and put the key into
`OTEL_EXPORTER_OTLP_TRACES_HEADERS`. *Check:* the Explore view of Grafana with a Tempo data source.

*Run:* no, written from the docs only.

## Langfuse Cloud (traces)

Takes: **traces only** ([docs](https://langfuse.com/integrations/native/opentelemetry)). Name the address
of the traces and leave the general one unset. The key is the secret key of your project, in the
environment only, never in `config.toml`:

```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://cloud.langfuse.com/api/public/otel/v1/traces
export OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer <secret key>,langfuse-project-id=<project id>,x-langfuse-ingestion-version=4"
klobuk serve --dispatch
```

Use the host of your data region (`us.cloud.langfuse.com`, `jp.cloud.langfuse.com`). The header
`x-langfuse-ingestion-version=4` makes new data show up at once.

*Check that data arrives:* the traces list of your project; a trace is named `<issue> run <attempt>`,
and the spans of one issue share a session. `klobuk repo doctor` shows when the receiver last took
traces.

*Run:* no, written from the docs only.

## Any other OTLP receiver

Takes: whatever the receiver says it takes. It must speak **OTLP over HTTP** (not only gRPC).

1. Find its OTLP/HTTP address in its documentation; look for "OTLP" and "HTTP" (not the gRPC port 4317).
2. If it gives a base address (to which the SDK adds `/v1/...`), set `OTEL_EXPORTER_OTLP_ENDPOINT`.
   If it gives a full address for one kind, set `OTEL_EXPORTER_OTLP_<KIND>_ENDPOINT` to that address
   exactly.
3. Put the key into `OTEL_EXPORTER_OTLP_HEADERS` (or the per-kind variable) in the form the receiver
   asks for, for example `api-key=<key>`. It stays in the environment, never in `config.toml`.
4. Turn off the kinds it does not take, for example `OTEL_LOGS_EXPORTER=none`.

*Check that data arrives:* `klobuk repo doctor` shows when the receiver last took each kind, and a send
it refuses is warned about once by the loop.

If the sessions need the key too (see [above](#worker-and-reviewer-sessions)), send everything through
a Collector that adds it. In `collector.yaml`, for a receiver that takes all three kinds:

```yaml
exporters:
  otlp_http/vendor:
    endpoint: https://otlp.example.com
    headers:
      api-key: ${env:VENDOR_API_KEY}
```

Add it to the `exporters` of each pipeline, pass `VENDOR_API_KEY` to the Collector's container with
`environment:` in the compose file, and point Klobuk at `http://localhost:4318`.

*Run:* no, this section is general advice.
