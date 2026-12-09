![Sistem Jedan: kode mode jev your agent](assets/hero.png)

# sistem jedan

A code-mode MCP server. An agent submits JavaScript through one tool, `execute`. The server runs it in a fresh [QuickJS](https://quickjs-ng.github.io/quickjs/) runtime, where `system1.decide()` queries OpenRouter's [Decisions API](https://openrouter.ai/docs/guides/features/decisions). The execution returns a JSON result.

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

Unknown keys are rejected. Keep the file at mode `600`. The API key is never exposed to JavaScript.

## Usage

The server speaks MCP over stdio only. To register it with Claude Code:

```sh
claude mcp add --scope user --transport stdio sistem-jedan -- ~/.nix-profile/bin/sistem-jedan
```

`execute` takes `{ "code": string }`. The code is the body of an async function, so top-level `await` works. It must `return` a JSON-serializable value, which comes back as `{ "result": value }`. A failed execution returns `isError: true` with a text message.

`system1.decide({ state, questions })`:

- `state` is a string, object or array.
- `questions` maps names (1–64 chars of `A-Z a-z 0-9 _ -`) to questions. Each question takes optional `instructions`.

| `type` | `criteria` | Answer |
| --- | --- | --- |
| `noul` | optional `{ true, false }`; needs `instructions` if omitted | `noul`: probability 0–1 |
| `choice` | `{ id: "description", … }`, at least 2 | `choice`: an id; optional `probabilities` |
| `score` | `["lowest", …, "highest"]`, at least 2 | `score`: 0 to `length - 1`, often fractional; optional `probabilities`, `legend` |

Any answer can be `{ type: "refusal" }`, so check `answer.type`. The server checks that each response answers exactly the asked questions with the matching type, that a choice is one of the criteria, that a score is in range and that every probability and confidence is between 0 and 1. It does not check the probabilities for consistency. Responses that fail these checks reject. A failed `decide()` rejects with an `Error` whose message starts with `system1.decide:`.

## Execution guarantees

- Each execution gets a fresh QuickJS runtime, so no state carries over between executions.
- One deadline (`timeout_seconds`) covers synchronous JavaScript, including loops and regular expressions, and pending promises and decisions. A promise that never settles fails with a timeout.
- Memory is limited to 64 MiB by QuickJS's native allocation accounting, and the native stack to 512 KiB. Exhausting either throws a JavaScript exception (`InternalError: out of memory`, `RangeError: Maximum call stack size exceeded`). Scripts can catch it. If it is uncaught, the execution fails. The memory limit covers only QuickJS heap allocations. It doesn't cover host memory, such as HTTP buffers and parsed requests.
- When the MCP client cancels a request, the execution stops, including synchronous loops and in-flight decisions.
- Scripts have no filesystem, environment variables, modules, timers or network access. The only host API is `system1.decide()`, which can only reach the configured endpoint.
- Decisions run concurrently with `Promise.all`. At most 8 inference requests run at once across the server, and extra calls queue within the deadline.
- At most 4 executions run at once. Extra executions fail immediately.
- Each execution can make up to 32 `decide()` calls, and every call counts, including rejected ones. Limits: 1 MiB of JSON per `decide()` input, 1 MiB per provider response, 1 MiB of JSON in the result, 1 MiB of source and 8 KiB per error message.

## Examples

Several decisions at once, returning only what matters:

```js
const commits = [
  { sha: "a1f3", message: "Fix typo in README" },
  { sha: "b7c2", message: "Drop legacy users table" },
];
const results = await Promise.all(commits.map(async (commit) => {
  const { answers } = await system1.decide({
    state: commit,
    questions: { risky: { type: "noul", instructions: "Could this break production?" } },
  });
  return { sha: commit.sha, risk: answers.risky.type === "noul" ? answers.risky.noul : null };
}));
return results.filter((r) => r.risk === null || r.risk > 0.7);
```

Several question types in one decision:

```js
const { answers: a } = await system1.decide({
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
  system1.decide({ state: item, questions: { relevant: { type: "noul", instructions: "Is this relevant?" } } })
));
return settled.map((s) => s.status === "fulfilled" ? s.value.answers.relevant : { error: s.reason.message });
```
