![Sistem Jedan: kode mode jev your agent](assets/hero.png)

# sistem jedan

A code-mode MCP server. An agent submits JavaScript or TypeScript through one tool, `execute`. The server runs it in a fresh, OS-sandboxed [Ibex](https://github.com/expo/ibex) worker process, where `tools.system1.decide()` queries OpenRouter's [Decisions API](https://openrouter.ai/docs/guides/features/decisions). The execution returns a JSON result.

> **Experimental.** The interface and config format may change. The Decisions API is in alpha.

## Installation

You need [Nix](https://nixos.org/download/) with flakes and an [OpenRouter](https://openrouter.ai) API key.

```sh
nix profile add github:davidabram/sistem-jedan
```

## Configuration

A provider configuration is required. The server reads the path given as its only argument, or `$XDG_CONFIG_HOME/sistem-jedan/config.toml` (default `~/.config/sistem-jedan/config.toml`). If the file is missing or invalid, the server prints the error to stderr and exits.

```toml
[provider]
endpoint = "https://openrouter.ai/api/alpha/decisions"
model = "typesafe/jev-1.14"
api_key = "<your OpenRouter API key>"

[execution]
timeout_seconds = 30   # optional, 1–3600, default 30
```

Unknown keys are rejected. Keep the file at mode `600`. The API key stays in the server process and never reaches a worker.

## Usage

The server speaks MCP over stdio only. To register it with Claude Code:

```sh
claude mcp add --scope user --transport stdio sistem-jedan -- ~/.nix-profile/bin/sistem-jedan
```

`execute` takes `{ "code": string }`, in JavaScript or TypeScript. Top-level `await` works. The code must `return` a JSON-serializable value or end with an expression, which comes back as `{ "result": value }`. `null` is a valid result. `undefined` and no value are errors. A failed execution returns `isError: true` with a text message.

`tools.system1.decide({ state, questions })`:

- `state` is a string, object or array.
- `questions` maps names (1–64 chars of `A-Z a-z 0-9 _ -`) to questions. Each question takes optional `instructions`.

| `type` | `criteria` | Answer |
| --- | --- | --- |
| `noul` | optional `{ true, false }`; needs `instructions` if omitted | `noul`: probability 0–1 |
| `choice` | `{ id: "description", … }`, at least 2 | `choice`: an id; optional `probabilities` |
| `score` | `["lowest", …, "highest"]`, at least 2 | `score`: 0 to `length - 1`, often fractional; optional `probabilities`, `legend` |

Any answer can be `{ type: "refusal" }`, so check `answer.type`. The server checks that each response answers exactly the asked questions with the matching type, that a choice is one of the criteria, that a score is in range and that every probability and confidence is between 0 and 1. It does not check the probabilities for consistency. Responses that fail these checks reject. A failed `decide()` rejects with an `Error` whose message starts with `system1.decide:`. A call without `state` or `questions`, with input that isn't JSON or over the call limit throws a `TypeError` immediately instead.

## Execution guarantees

- Each execution runs in a fresh worker process, so no state carries over between executions. Built-in objects and `tools` are frozen.
- Scripts run in Ibex's bytecode interpreter only, with no AOT compilation, shared memory or Web APIs.
- One deadline (`timeout_seconds`) covers synchronous code and pending promises and decisions. An execution also stops after 1,000 million fuel units of interpreted instructions. Infinite loops and regular expressions end on whichever limit comes first.
- The heap is limited to 64 MiB. The limit covers only the sandbox heap, not the rest of the worker process or the server's HTTP buffers and parsed requests.
- Running out of time, fuel or memory stops the execution, and scripts can't catch it. Deep recursion throws a catchable `RangeError`.
- An execution fails immediately if it ends waiting on a promise that can never settle.
- When the MCP client cancels a request, the server kills the worker and cancels its in-flight decisions.
- Scripts have no filesystem, environment variables, modules, timers, Web APIs, network access, `eval` or `Function`. The only host API is `tools.system1.decide()`, which can only reach the configured endpoint.
- `Date.now()` returns the time the execution started and doesn't advance.
- Decisions run concurrently with `Promise.all`. At most 8 inference requests run at once across the server, and extra calls queue within the deadline.
- At most 4 executions run at once. Extra executions fail immediately.
- Each execution can make up to 32 `decide()` calls, including calls the server rejects. Limits: 1 MiB of JSON per `decide()` input, 1 MiB per provider response, 1 MiB of JSON in the result, 1 MiB of source and 8 KiB per error message.

## Architecture

There is one executable with three modes:

- `sistem-jedan [CONFIG_PATH]` is the MCP server. It reads the configuration, holds the API key and runs the Decisions API client.
- `sistem-jedan --worker` is Ibex's own NDJSON worker (`ibex_agent::worker::run_worker`). The server starts a fresh one for every `execute` call and kills it afterwards. There is no pool and no reuse.
- `sistem-jedan --sandbox-selftest` runs Ibex's strict OS sandbox self-test and exits.

The worker modes are chosen before the Tokio runtime starts and before any configuration or credentials are read. For each execution the server starts a supervisor task that owns the execution slot, the worker process and the worker's decisions. The supervisor:

1. Starts `sistem-jedan --worker` with an empty environment and piped stdin, stdout and stderr.
2. Sends Ibex's `initTools` message, registering `system1.decide` as the only tool, then a `run` message with the code, the fuel budget, the remaining time and a grant of only `system1.decide`.
3. Answers each `toolCall` from the worker by running the decision in the server and sending back a `toolResult`, until the worker sends `runResult`.
4. Cancels and joins outstanding decisions, kills and reaps the worker, and only then frees the execution slot. This happens after success, failure, timeout, cancellation, a crash or a protocol error, and also if the MCP request handler is dropped, which cancels the supervisor but doesn't stop its cleanup. When the server shuts down, it waits for every supervisor to finish.

One deadline, measured by the server, covers worker startup, compilation, execution, decisions and handling the result.

## Security boundary

The worker is treated as untrusted. It has no credentials, and the server checks everything it sends:

- Only `initToolsResult`, `toolCall`, `cancelTool`, `runResult` and `error` messages are accepted, each with a fixed shape. Anything else, an unknown run ID, a call ID used earlier in the execution or a message over 8 MiB ends the execution and kills the worker.
- Replies to a cancelled call are dropped, never sent to the worker.
- Calls to any tool other than `system1.decide`, or more than 32 calls, end the execution. The server validates every request and response itself and limits inference to 8 concurrent requests across all executions.

The worker confines itself with Ibex's strict OS sandbox before it reads any input, and exits if any step fails. Execution never falls back to running in the server process. The sandbox:

- closes inherited file descriptors except stdio, clears the environment and disables core dumps;
- sets `PR_SET_NO_NEW_PRIVS` and makes the process non-dumpable, so other processes of the same user can't read its memory or environment;
- sets `RLIMIT_NOFILE` to 0 and installs a seccomp-bpf allowlist that blocks `open`, `socket`, `connect`, `execve`, executable mappings and signals to other processes.

Ibex also reserves a hardened virtual address cage around the sandbox heap.

The strict sandbox needs Linux on x86_64 or aarch64 with seccomp filters allowed. It needs no privileges, containers, Bubblewrap or Docker-in-Docker. To check a deployment, run this inside it:

```sh
IBEX_TEST_SECRET=1 sistem-jedan --sandbox-selftest
```

It exits with status 0 and prints `ok: strict OS sandbox active (linux-seccomp-allowlist)` if the sandbox works there. If it fails, every `execute` call fails too.

### Limitations

- The strict sandbox has passed its self-test on a NixOS x86_64 host. It hasn't been run on Railway or aarch64 yet, so neither is known to be supported.
- The sandbox can't stop a worker from using CPU or writing to its stdout and stderr until the deadline. The server reads at most 8 MiB per message, and at most 4 KiB of stderr when a worker crashes.
- Memory is limited for the sandbox heap only. The worker process itself has no memory limit beyond the host's or the container's.
- Each execution starts a new process, which adds a few milliseconds of startup.
- On macOS, the worker refuses to start, because the strict sandbox is Linux-only.

## Examples

Several decisions at once, returning only what matters:

```js
const commits = [
  { sha: "a1f3", message: "Fix typo in README" },
  { sha: "b7c2", message: "Drop legacy users table" },
];
const results = await Promise.all(commits.map(async (commit) => {
  const { answers } = await tools.system1.decide({
    state: commit,
    questions: { risky: { type: "noul", instructions: "Could this break production?" } },
  });
  return { sha: commit.sha, risk: answers.risky.type === "noul" ? answers.risky.noul : null };
}));
return results.filter((r) => r.risk === null || r.risk > 0.7);
```

Several question types in one decision:

```js
const { answers: a } = await tools.system1.decide({
  state: "The export button does nothing in Safari.",
  questions: {
    bug: { type: "noul", instructions: "Is this a bug?" },
    area: { type: "choice", criteria: { frontend: "Browser UI", backend: "Server or API" } },
    severity: { type: "score", criteria: ["Cosmetic", "Minor", "Major", "Blocking"] },
  },
});
return {
  bug: a.bug.type === "noul" ? a.bug.noul : null,
  area: a.area.type === "choice" ? a.area.choice : null,
  severity: a.severity.type === "score" ? Math.round(a.severity.score) : null,
};
```

Keeping partial results when some decisions fail:

```js
const items = ["first", "second", "third"];
const settled = await Promise.allSettled(items.map((item) =>
  tools.system1.decide({ state: item, questions: { relevant: { type: "noul", instructions: "Is this relevant?" } } })
));
return settled.map((s) => s.status === "fulfilled" ? s.value.answers.relevant : { error: s.reason.message });
```
