![Sistem Jedan: kode mode jev your agent](assets/hero.png)

# sistem jedan

A code-mode MCP server. An agent submits JavaScript or TypeScript through one tool, `execute`. The server runs it in a fresh [Ibex](https://github.com/expo/ibex) Code Mode sandbox, where `tools.system1.decide()` queries OpenRouter's [Decisions API](https://openrouter.ai/docs/guides/features/decisions). The execution returns a JSON result.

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

Unknown keys are rejected. Keep the file at mode `600`. The API key stays in the Rust host and is never exposed to scripts.

## Usage

The server speaks MCP over stdio only. To register it with Claude Code:

```sh
claude mcp add --scope user --transport stdio sistem-jedan -- ~/.nix-profile/bin/sistem-jedan
```

`execute` takes `{ "code": string }`, in JavaScript or TypeScript. Top-level `await` works. The code must `return` a JSON-serializable value or end with an expression, which comes back as `{ "result": value }`. A failed execution returns `isError: true` with a text message.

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

- Each execution gets a fresh Ibex sandbox, so no state carries over between executions. Built-in objects and `tools` are frozen.
- Scripts run in Ibex's bytecode interpreter only, with no AOT compilation or shared memory.
- One deadline (`timeout_seconds`) covers synchronous code and pending promises and decisions. An execution also stops after 1,000 million fuel units of interpreted instructions. Infinite loops and regular expressions end on whichever limit comes first.
- The heap is limited to 64 MiB. The limit covers only the sandbox heap. It doesn't cover host memory, such as HTTP buffers and parsed requests.
- Running out of time, fuel or memory stops the execution, and scripts can't catch it. Deep recursion throws a catchable `RangeError`.
- An execution fails immediately if it ends waiting on a promise that can never settle.
- When the MCP client cancels a request, the execution stops, including synchronous loops and in-flight decisions.
- Scripts have no filesystem, environment variables, modules, timers, Web APIs, network access, `eval` or `Function`. The only host API is `tools.system1.decide()`, which can only reach the configured endpoint. Ibex reserves a hardened virtual address cage around the sandbox heap.
- `Date.now()` returns the time the execution started and doesn't advance.
- Decisions run concurrently with `Promise.all`. At most 8 inference requests run at once across the server, and extra calls queue within the deadline.
- At most 4 executions run at once. Extra executions fail immediately.
- Each execution can make up to 32 `decide()` calls, including calls the server rejects. Limits: 1 MiB of JSON per `decide()` input, 1 MiB per provider response, 1 MiB of JSON in the result, 1 MiB of source and 8 KiB per error message.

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
