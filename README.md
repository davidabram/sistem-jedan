![Sistem Jedan: kode mode jev your agent](assets/hero.png)

# sistem jedan

A code-mode MCP server. An agent submits JavaScript through one tool, `execute`. The server runs it in a fresh [QuickJS](https://quickjs-ng.github.io/quickjs/) runtime, where two host APIs are available. `system1.decide()` makes probabilistic judgments through OpenRouter's [Decisions API](https://openrouter.ai/docs/guides/features/decisions). `logic.evaluate()` makes symbolic inferences by running [Ascent](https://github.com/s-arash/ascent) Datalog rules in [ascent-interpreter](https://github.com/pterror/ascent-interpreter). The execution returns a JSON result.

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

`logic.evaluate({ program, facts, query })` runs an Ascent program in a fresh interpreter. It returns synchronously.

- `program` is Ascent source code. User-defined `.dl` rule files work unchanged: pass their contents as a string. Scripts can't read files, so the agent has to embed the contents in the code.
- `facts` is optional. It maps relation names to arrays of tuples, for example `{ edge: [[1, 2]] }`. A fact for a nullary relation is `[[]]`.
- `query` lists the relations to return. The result maps each name to its tuples, sorted in ascending order.

Relations named in `facts` or `query` may only have `String`, `bool`, `i32` and `f64` columns. An `i32` value must be an integer in range. An `f64` accepts any JSON number. A NaN or infinite result can't be returned. Unknown relations, unsupported column types, wrong arity, type mismatches and invalid programs throw an `Error` whose message starts with `logic.evaluate:`.

```js
return logic.evaluate({
  program: `
    relation edge(i32, i32);
    relation path(i32, i32);
    path(x, y) <-- edge(x, y);
    path(x, z) <-- edge(x, y), path(y, z);
  `,
  facts: { edge: [[1, 2], [2, 3]] },
  query: ["path"],
});
// { "path": [[1, 2], [1, 3], [2, 3]] }
```

The interpreter supports rules, `if` conditions, stratified negation (`!rel(x)`), aggregation and lattices. It does not reject programs whose negation can't be stratified. Their results depend on evaluation order.

## Execution guarantees

- Each execution gets a fresh QuickJS runtime, so no state carries over between executions.
- One deadline (`timeout_seconds`) covers synchronous JavaScript, including loops and regular expressions, and pending promises and decisions. A promise that never settles fails with a timeout.
- Memory is limited to 64 MiB by QuickJS's native allocation accounting, and the native stack to 512 KiB. Exhausting either throws a JavaScript exception (`InternalError: out of memory`, `RangeError: Maximum call stack size exceeded`). Scripts can catch it. If it is uncaught, the execution fails. The memory limit covers only QuickJS heap allocations. It doesn't cover host memory, such as HTTP buffers and parsed requests.
- When the MCP client cancels a request, the execution stops, including synchronous loops and in-flight decisions.
- Scripts have no filesystem, environment variables, modules, timers or network access. The host APIs are `system1.decide()`, which can only reach the configured endpoint, and `logic.evaluate()`, which runs in-process and has no I/O.
- Decisions run concurrently with `Promise.all`. At most 8 inference requests run at once across the server, and extra calls queue within the deadline.
- At most 4 executions run at once. Extra executions fail immediately.
- Each execution can make up to 32 `decide()` calls, and every call counts, including rejected ones. Limits: 1 MiB of JSON per `decide()` input, 1 MiB per provider response, 1 MiB of JSON in the result, 1 MiB of source and 8 KiB per error message.
- Each `logic.evaluate()` call gets a fresh engine, so no facts or rules carry over between calls. The interpreter interns strings in a per-thread table that is never cleared. Repeated evaluations with many distinct strings keep that memory allocated.
- `logic.evaluate()` runs natively and is **not** constrained by QuickJS's memory limit, interrupt handler or deadline. It takes up to 1 MiB of JSON input and fails after 10,000 fixpoint iterations per stratum, and its result counts toward the 1 MiB result limit. A single iteration can still use unbounded memory and time, for example with a large cross product. The deadline and cancellation take effect only after the call returns. Native interpreter panics are caught and reported as errors.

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

A probabilistic judgment feeding deterministic rules. Jev estimates the risk and Ascent decides what follows. A refusal produces no `answered` fact, so the second rule requires review instead of treating the refusal as low risk:

```js
const { answers } = await system1.decide({
  state: "Remove the users table",
  questions: { risky: { type: "noul", instructions: "Could this cause data loss?" } },
});
const answer = answers.risky;
return logic.evaluate({
  program: `
    relation risk(i32);
    relation answered();
    relation require_review();

    require_review() <-- risk(p), if *p >= 80;
    require_review() <-- !answered();
  `,
  facts: {
    risk: answer.type === "noul" ? [[Math.round(answer.noul * 100)]] : [],
    answered: answer.type === "noul" ? [[]] : [],
  },
  query: ["require_review"],
});
// { "require_review": [[]] } when review is required, otherwise { "require_review": [] }
```

Keeping partial results when some decisions fail:

```js
const items = ["first", "second", "third"];
const settled = await Promise.allSettled(items.map((item) =>
  system1.decide({ state: item, questions: { relevant: { type: "noul", instructions: "Is this relevant?" } } })
));
return settled.map((s) => s.status === "fulfilled" ? s.value.answers.relevant : { error: s.reason.message });
```
