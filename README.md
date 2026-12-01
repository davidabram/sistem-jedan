![Sistem Jedan: kode mode jev your agent](assets/hero.png)

# sistem jedan

An MCP server that lets AI coding agents run [Roc](https://www.roc-lang.org) programs that query System 1 models through OpenRouter's [Decisions API](https://openrouter.ai/docs/guides/features/decisions).

> **Experimental.** The interface, config format and error kinds may change. The Decisions API is in alpha.

## What is it?

`sistem-jedan` (Croatian for "system one") is a small Rust MCP server with one tool: `execute`. It runs a Roc 0.1.0 program in a sandboxed interpreter, where `System1.decide!` asks a System 1 model for a structured judgment: a probability, a choice or a score.

**Why code mode?** Asking about 50 commits through a plain `decide` tool takes 50 tool calls, and all 50 answers land in the agent's context. With `execute`, the agent writes one program that runs the decisions concurrently, filters them, and returns only the risky ones.

The API key stays in the server's config. Programs never see it and can reach the network only through `System1`.

## Quick Start

You need [Nix](https://nixos.org/download/) with flakes (`x86_64-linux`, `aarch64-linux` or `aarch64-darwin`), an [OpenRouter](https://openrouter.ai) API key, and [Claude Code](https://claude.com/claude-code).

**1. Install**

```sh
nix profile add github:davidabram/sistem-jedan   # older Nix: nix profile install
```

The first build compiles the pinned Roc interpreter from source, which takes several minutes. The installed `sistem-jedan` is a single self-contained executable.

**2. Create the config** (owner-only permissions)

```sh
config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/sistem-jedan"
install -d -m 700 "$config_dir"
(umask 077 && curl -fsSL -o "$config_dir/config.toml" \
  https://raw.githubusercontent.com/davidabram/sistem-jedan/main/config.example.toml)
"${EDITOR:-vi}" "$config_dir/config.toml"
```

**3. Set your key and model.** Replace the placeholder `api_key` with your OpenRouter key. `model` can be any Decisions API model:

```toml
[provider]
endpoint = "https://openrouter.ai/api/alpha/decisions"
model = "typesafe/jev-1.14"          # any Decisions API model
api_key = "<your OpenRouter API key>"
```

**4. Register with Claude Code**

```sh
claude mcp add --scope user --transport stdio sistem-jedan -- ~/.nix-profile/bin/sistem-jedan
```

**5. Verify**

```sh
claude mcp get sistem-jedan
```

If it fails to connect, run `~/.nix-profile/bin/sistem-jedan` directly. A bad config is logged to stderr and the server exits. A good config logs `compiled the Roc interpreter` and then waits on stdin; press Ctrl-D to stop it.

**6. Try it.** In Claude Code, ask:

> Use the sistem-jedan execute tool to ask System1 whether a commit titled "Drop legacy users table" is risky.

## Your first program

`execute` takes `{ "code": string }`. The code is a headerless Roc 0.1.0 program: define `main!`, call `Output.write!` once with a JSON string, and return `Ok({})`.

```roc
main! = || {
    Output.write!(Json.to_str({ message: "Hello from Roc" }))?
    Ok({})
}
```

```json
{ "result": { "message": "Hello from Roc" } }
```

The server parses the string you pass to `Output.write!` and returns it as `result`. Nothing else the program does reaches the agent.

## Your first decision

A decision request is a JSON string with `state` and `questions`. `System1.decide!` returns the response as a JSON string, which `Json.parse` decodes into the record type you annotate. Unknown fields are ignored, so declare only what you read.

Any answer can be a model refusal, `{ "type": "refusal" }`, with no other fields. Decode `type` first, and decode the type-specific field only when the answer isn't a refusal:

```roc
Kind : { answers : { risky : { type : Str } } }
Risk : { answers : { risky : { noul : Dec } } }

main! = || {
    json = System1.decide!(Json.to_str({
        state: { file: "src/checkout.js", diff: "-  total = subtotal + tax;\n+  total = subtotal;" },
        questions: { risky: { type: "noul", instructions: "Could this break production?" } },
    }))?
    kind : Kind
    kind = Json.parse(json)?
    if kind.answers.risky.type == "refusal" {
        Output.write!(Json.to_str({ refused: Bool.True }))?
    } else {
        risk : Risk
        risk = Json.parse(json)?
        Output.write!(Json.to_str({ refused: Bool.False, risky: risk.answers.risky.noul }))?
    }
    Ok({})
}
```

```json
{ "result": { "refused": false, "risky": 0.93 } }
```

The probability is model output and varies between runs.

## How code mode works

```text
agent ── execute({ code }) ──▶ Roc interpreter ── System1.decide! ──▶ Decisions API
agent ◀── { "result": … } ──── Roc interpreter ◀── validated answers ──┘
```

The interpreter is the Roc 0.1.0 frontend and LIR interpreter compiled to WebAssembly, plus a small System1 platform. It is embedded in the executable and runs inside [Wasmtime](https://wasmtime.dev). Rust owns everything else: request admission, budgets, concurrency limits and the Decisions API client.

## Writing Roc programs

Programs are Roc 0.1.0. The parts you need most:

| Construct | Example |
| --- | --- |
| Binding and annotation | `count : I64` then `count = 20` |
| Record and list | `{ sha: "a1f3", risk: 0.4 }`, `["a", "b"]` |
| Function | `double = \|n\| n * 2` |
| Effectful function | names end in `!`, such as `System1.decide!(request)` |
| Method call | `items.map(f)`, `items.keep_if(f)`, `items.len()`, `n.to_str()` |
| Pairing two lists | `List.map2(items, results, \|item, result\| { item, result })` |
| Interpolation | `"${sha}: ${risk.to_str()}"` |
| Condition | `if risk > 0.7 { "high" } else { "low" }` |
| Pattern match | `match result { Ok(json) => …, Err(DecisionFailed(error)) => … }` |
| Loop with accumulator | `var $risky = []`, `for c in commits { $risky = $risky.append(c.sha) }` |
| Early return on `Err` | `json = System1.decide!(request)?` |
| Booleans | `Bool.True`, `Bool.False`, or a comparison such as `risk > 0.5` |

A one-field record needs an explicit value, `{ status: status }`, because `{ status }` is a block that evaluates to `status`. Wrap statements inside a `match` branch in braces, for example `Err(_) => { $failed = $failed.append(sha) }`. Use `Dec` for numbers you decode. A compile error comes back as `compile_error` with Roc's diagnostics and line numbers that refer to your code.

The platform provides:

```text
System1.decide! : Str => Try(Str, [DecisionFailed({ kind : Str, message : Str })])
System1.decide_all! : List(Str) => List(Try(Str, [DecisionFailed({ kind : Str, message : Str })]))
Output.write! : Str => Try({}, [OutputNotJson, OutputTooLarge])
Json.to_str : value -> Str
Json.parse : Str -> Try(value, [InvalidJson(Str)])
```

- `System1.decide!` sends one decision request and returns the response JSON.
- `System1.decide_all!` sends up to 256 requests concurrently and returns their results in input order. One failed decision doesn't affect the others.
- `Output.write!` sets the final result. It returns `Err(OutputNotJson)` or `Err(OutputTooLarge)` for a result it rejects, and fails the execution if it is called again after accepting one.
- `Json.to_str` encodes records, lists, strings, numbers and booleans. `Json.parse` decodes into the annotated type and fails with `InvalidJson` when a declared field is missing or has another type.

## Examples

Each example is a complete program. The test suite runs every example in this README through the MCP handler.

### Concurrent decisions

Put independent decisions in one `decide_all!` call. They run concurrently, and the results come back in request order:

```roc
Kind : { answers : { risky : { type : Str } } }

commits = [
    { sha: "a1f3", message: "Fix typo in README" },
    { sha: "b7c2", message: "Drop legacy users table" },
    { sha: "c9d0", message: "Bump lodash to 4.17.21" },
]

request : { sha : Str, message : Str } -> Str
request = |commit| Json.to_str({
    state: commit,
    questions: { risky: { type: "noul", instructions: "Could this commit break production?" } },
})

answer_type : Try(Str, [DecisionFailed({ kind : Str, message : Str })]) -> Str
answer_type = |result| {
    match result {
        Ok(json) => {
            match Json.parse(json) {
                Ok(decision) => {
                    kind : Kind
                    kind = decision
                    kind.answers.risky.type
                }
                Err(_) => "undecodable"
            }
        }
        Err(DecisionFailed({ kind, message: _ })) => "failed: ${kind}"
    }
}

main! = || {
    results = System1.decide_all!(commits.map(request))
    Output.write!(Json.to_str(List.map2(commits, results, |commit, result| { sha: commit.sha, answer: answer_type(result) })))?
    Ok({})
}
```

Some MCP clients, including Claude Code, run tool calls one at a time, so batching inside one program is how you get concurrency.

### Chained decisions

Build a request from an earlier answer. A refusal here makes `Json.parse` fail, and `?` ends the program with `runtime_error`; handle refusals explicitly when that matters:

```roc
Area : { answers : { area : { choice : Str } } }
Severity : { answers : { severity : { score : Dec } } }

report = "The export button does nothing in Safari."

main! = || {
    area_json = System1.decide!(Json.to_str({
        state: report,
        questions: { area: { type: "choice", criteria: { frontend: "Browser UI", backend: "Server or API" } } },
    }))?
    area : Area
    area = Json.parse(area_json)?
    severity_json = System1.decide!(Json.to_str({
        state: { report, area: area.answers.area.choice },
        questions: { severity: { type: "score", criteria: ["Cosmetic", "Minor", "Major", "Blocking"] } },
    }))?
    severity : Severity
    severity = Json.parse(severity_json)?
    Output.write!(Json.to_str({ area: area.answers.area.choice, severity: severity.answers.severity.score }))?
    Ok({})
}
```

### Filtering decision results

Return only what the agent needs. Here, answered commits above a threshold:

```roc
Risk : { answers : { risky : { noul : Dec } } }

commits = [
    { sha: "a1f3", message: "Fix typo in README" },
    { sha: "b7c2", message: "Drop legacy users table" },
    { sha: "c9d0", message: "Bump lodash to 4.17.21" },
]

risk : Try(Str, [DecisionFailed({ kind : Str, message : Str })]) -> Dec
risk = |result| {
    match result {
        Ok(json) => {
            match Json.parse(json) {
                Ok(decision) => {
                    answer : Risk
                    answer = decision
                    answer.answers.risky.noul
                }
                Err(_) => 0
            }
        }
        Err(_) => 0
    }
}

main! = || {
    results = System1.decide_all!(commits.map(|commit| Json.to_str({
        state: commit,
        questions: { risky: { type: "noul", instructions: "Could this commit break production?" } },
    })))
    scored = List.map2(commits, results, |commit, result| { sha: commit.sha, risk: risk(result) })
    risky = scored.keep_if(|commit| commit.risk > 0.7).map(|commit| commit.sha)
    Output.write!(Json.to_str({ risky, checked: commits.len() }))?
    Ok({})
}
```

This treats refusals and failures as risk 0. The next two examples keep them apart.

### Handling model refusals

```roc
Kind : { answers : { relevant : { type : Str } } }
Relevant : { answers : { relevant : { noul : Dec } } }

relevance : Str -> Try(Dec, [Refused, InvalidJson(Str)])
relevance = |json| {
    kind : Kind
    kind = Json.parse(json)?
    if kind.answers.relevant.type == "refusal" {
        Err(Refused)
    } else {
        answer : Relevant
        answer = Json.parse(json)?
        Ok(answer.answers.relevant.noul)
    }
}

main! = || {
    json = System1.decide!(Json.to_str({
        state: "Rotate the staging database password",
        questions: { relevant: { type: "noul", instructions: "Is this security relevant?" } },
    }))?
    status = match relevance(json) {
        Ok(p) => if p > 0.5 { "relevant" } else { "not relevant" }
        Err(Refused) => "refused"
        Err(InvalidJson(_)) => "undecodable"
    }
    Output.write!(Json.to_str({ status: status }))?
    Ok({})
}
```

A refusal isn't a probability of 0. Report it separately.

### Handling individual decision failures

A failed decision is `Err(DecisionFailed({ kind, message }))`. In a batch, the other decisions still succeed:

```roc
items = ["Fix login redirect", "Update logo", "Rotate API keys"]

main! = || {
    requests = items.map(|item| Json.to_str({
        state: item,
        questions: { relevant: { type: "noul", instructions: "Is this security relevant?" } },
    }))
    results = System1.decide_all!(requests)
    var $answered = []
    var $failed = []
    for pair in List.map2(items, results, |item, result| { item, result }) {
        match pair.result {
            Ok(_) => { $answered = $answered.append(pair.item) }
            Err(DecisionFailed({ kind, message })) => { $failed = $failed.append({ item: pair.item, kind, message }) }
        }
    }
    Output.write!(Json.to_str({ answered: $answered, failed: $failed }))?
    Ok({})
}
```

Without a `[provider]` config, every decision fails with `provider_not_configured` and this program still returns a result.

### Returning structured JSON

Records become JSON objects, lists become arrays and `Dec` becomes a number. Field names come out in alphabetical order:

```roc
Labels : { answers : { area : { type : Str }, severity : { type : Str } } }

main! = || {
    json = System1.decide!(Json.to_str({
        state: "The export button does nothing in Safari.",
        questions: {
            area: { type: "choice", criteria: { frontend: "Browser UI", backend: "Server or API" } },
            severity: { type: "score", criteria: ["Cosmetic", "Minor", "Major", "Blocking"] },
        },
    }))?
    labels : Labels
    labels = Json.parse(json)?
    Output.write!(Json.to_str({
        report: { source: "issue tracker", words: 7 },
        answer_types: [labels.answers.area.type, labels.answers.severity.type],
        complete: labels.answers.area.type != "refusal" and labels.answers.severity.type != "refusal",
    }))?
    Ok({})
}
```

## Decisions API

A decision request is `{ state, questions }`:

- `state` is a string, object or array, nested at most 64 levels deep.
- `questions` maps names (1–64 chars: `A-Z a-z 0-9 _ -`) to questions. Answers come back under the same names.

Unknown fields are rejected. Every question accepts optional `instructions`. Instructions and criteria must not be blank.

| `type` | `criteria` | Answer |
| --- | --- | --- |
| `noul` | optional `{ true, false }`; needs `instructions` if omitted | `noul`: probability 0–1 |
| `choice` | required `{ id: "description", … }`, at least 2 | `choice`: an id; optional `probabilities` |
| `score` | required `["lowest", …, "highest"]`, at least 2 | `score`: probability-weighted level from 0 to `length - 1`, often fractional; optional `probabilities` and `legend` |

The response is `{ id, model, provider, answers, usage }`. Non-refusal answers may also include `confidence`. `id`, `provider`, `confidence` and the `usage` cost fields may be `null`, so don't declare them in the types you decode. **Any answer can be `{ "type": "refusal" }`, so always check `type`.**

Score probability and legend keys use canonical decimal levels such as `"0"` and `"1"`. Sparse maps are allowed. Probability maps must sum to 1 within 0.02. Responses are also checked for internal consistency:

- A `choice` must be at least as probable as every other listed choice, within 0.01. Ties are accepted. If the chosen id is missing from a sparse map, no listed choice may be more probable than the mass left unlisted.
- A `score` must be within `0.005 × (1 + sum of listed levels)` score units of the probability-weighted level of its `probabilities`. If the map sums to less or more than 1, the allowed range widens by the missing or excess mass times the highest level.

Responses that fail validation fail with `invalid_response`. The server never corrects or renormalizes a response.

These tolerances are this server's own policy. OpenRouter doesn't document how providers round probabilities or scores. They are sized so that a provider rounding each probability and the score independently to two decimals still passes. Coarser rounding can be rejected even though the response is otherwise legitimate.

## Configuration

The server looks for config in this order:

1. `--config <path>`, which must exist.
2. `$XDG_CONFIG_HOME/sistem-jedan/config.toml`, falling back to `~/.config/sistem-jedan/config.toml`.
3. If neither exists, the server starts without a provider and every decision fails with `provider_not_configured`.

```toml
[provider]                     # required
endpoint = "https://openrouter.ai/api/alpha/decisions"   # https, no credentials/query/fragment
model = "typesafe/jev-1.14"
api_key = "<your OpenRouter API key>"

[execution]                    # optional; defaults shown
timeout_seconds = 5            # whole execution, including compilation and HTTP (1–3600)
memory_limit_mb = 256          # interpreter linear memory; at least 214
# vcpu_per_execution = 0.5      # CPU share per execution (0–1]; unset = no cap
max_concurrent_requests = 8    # in-flight inference requests, shared across executions
max_concurrent_executions = 4  # running interpreters, shared across the server
max_calls_per_execution = 32   # decisions per execute
max_decision_input_total_mb = 8 # decision request JSON admitted per execute
```

Unknown keys are rejected. An invalid config is logged to stderr, and the server exits. That includes a `memory_limit_mb` below what the embedded interpreter needs to start; the error names the minimum. If your programs chain several decisions, raise `timeout_seconds`.

**Keep the file at mode `600` and never commit it.** The key is never logged, returned to the agent or exposed to Roc.

## Running over HTTP

By default the server speaks MCP over stdio. Pass `--http <address>` to serve [Streamable HTTP](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#streamable-http) at `/mcp` instead:

```sh
sistem-jedan --http 127.0.0.1:8080
claude mcp add --scope user --transport http sistem-jedan http://127.0.0.1:8080/mcp
```

The server accepts only `Host` headers of `localhost`, `127.0.0.1` and `::1`, which blocks DNS rebinding. To reach it under another name, bind a public address and allow each hostname clients use with `--allowed-host` (repeatable; add `name:port` to allow only that port):

```sh
sistem-jedan --http 0.0.0.0:8080 --allowed-host mcp.example.com
```

Other requests get `403 Forbidden`. Every HTTP session shares one set of execution and request limits and one compiled interpreter. SIGINT or SIGTERM closes open sessions and stops the server.

> **There is no authentication.** Anyone who can reach the port can run programs and spend your OpenRouter credit. Keep it on loopback or a private network, or put it behind a reverse proxy that authenticates and terminates TLS.

## Limits and sandbox

Every admitted `execute` call gets a fresh Wasmtime store and interpreter instance, so nothing carries over between executions. Programs have no filesystem, environment variables, clock, modules or network access other than `System1`. The interpreter has no WASI imports; its only host functions are the System1, output and diagnostic calls.

| Limit | Exceeded → |
| --- | --- |
| `timeout_seconds` | `timeout` (also stops infinite loops) |
| `memory_limit_mb` | `out_of_memory` |
| fuel, 30 billion units per second of `timeout_seconds` | `fuel_exhausted` |
| `vcpu_per_execution` | CPU-bound work is paused to stay under the share; it gets less done before `timeout` |
| `max_concurrent_executions` | `execution_capacity` immediately, before an interpreter is created |
| `max_concurrent_requests` | extra decisions queue, and the wait counts toward the deadline |
| `max_calls_per_execution` | `call_limit_exceeded` for the decisions over the limit |
| `max_decision_input_total_mb` | `input_budget_exceeded` for the decisions over the limit |
| 64 KiB of UTF-8 Roc source (fixed) | `source_too_large` |
| 1 MiB of JSON per decision request (fixed) | `invalid_input` for that decision (uses up neither budget) |
| 256 requests or 16 MiB per `decide_all!` call (fixed) | `batch_too_large` |
| 16 MiB of decision responses per `decide!` or `decide_all!` call (fixed) | `response_too_large` |
| 1 MiB of final output (fixed) | `Err(OutputTooLarge)`, then `result_too_large` if the program doesn't recover |

**Deadline.** `timeout_seconds` covers the whole execution: instantiation, compiling your program, interpreting it, waiting for inference permits and providers, and validating the output. Compiling a program takes about 0.5 s of CPU, so leave room for it. Cancellation and expiry drop in-flight inference requests, release every permit and never return a partial result.

**Fuel.** Wasmtime counts executed guest instructions as fuel, and the interpreter stops with `fuel_exhausted` when the budget runs out. The budget is 30 billion units per second of `timeout_seconds` (150 billion with the defaults). On an x86_64 reference machine one unthrottled core spends about 28 billion units per second compiling and about 10 billion per second interpreting, so the deadline is normally reached first. Fuel is a deterministic cap on guest work that doesn't depend on the wall clock or the CPU share. It doesn't measure CPU time.

**Memory.** `memory_limit_mb` caps the interpreter's WebAssembly linear memory. The embedded interpreter reserves about 213 MiB when it starts (a 128 MiB compiler arena, a 64 MiB stack and static data), so the minimum is 214 MiB and the default is 256 MiB. Roc values allocated while the program runs come out of the remaining headroom. Linear memory is reserved address space, not resident memory: a running execution adds about 80 MiB to the process RSS, and that memory is returned to the system when the execution ends. Host memory outside the guest, such as parsed decision requests and HTTP buffers, isn't counted. Running out of the interpreter's fixed compiler arena is also reported as `out_of_memory`.

**CPU share.** Each execution runs on its own thread, so CPU-bound programs don't delay MCP requests or inference responses. With `vcpu_per_execution`, the server measures that thread's CPU time each time the interpreter yields (about every million units of fuel) and pauses it whenever it gets ahead of its share. The pause is an asynchronous sleep that respects cancellation and the deadline. Waiting on `System1` uses no CPU and earns at most 10 ms of extra credit. Busy programs use at most `max_concurrent_executions` × `vcpu_per_execution` CPUs in total. The share also applies to compilation: with 0.25 vCPU, compiling a program takes about 2 s, so raise `timeout_seconds` with it.

**Startup.** The server compiles the embedded interpreter once at startup with Cranelift, using all available cores: about 2 s on 24 cores, 4 s on 4 cores and 14 s on one. Compilation briefly peaks at 0.45–1.1 GB RSS, depending on the core count, and the idle server then settles at about 100–150 MB. If compilation fails or `memory_limit_mb` is too small, the server logs the reason and exits. Every execution, HTTP session and cloned server shares the compiled module.

To size a container, give it `max_concurrent_executions` × `vcpu_per_execution` CPUs plus headroom for the server. For memory, start from about 150 MB + `max_concurrent_executions` × (80 MB + the Roc values your programs build + a few times `max_decision_input_total_mb`), and make sure the startup peak fits. This is an estimate, not a guaranteed bound.

## Errors

A failed `execute` call returns `isError: true` with:

```json
{ "error": { "kind": "timeout", "message": "execution exceeded the 5000ms deadline" } }
```

| `kind` | Meaning |
| --- | --- |
| `invalid_arguments` | arguments other than one string `code` |
| `source_too_large` | more than 64 KiB of source |
| `compile_error` | Roc syntax or type error; the message holds Roc's diagnostics |
| `runtime_error` | `main!` returned `Err`, the program crashed or hit a runtime error such as division by zero |
| `timeout` | the deadline expired |
| `cancelled` | the client cancelled the request |
| `out_of_memory` | the program exceeded `memory_limit_mb` or the compiler arena |
| `fuel_exhausted` | the fuel budget ran out |
| `execution_capacity` | all `max_concurrent_executions` slots are busy |
| `missing_output` | the program finished without calling `Output.write!` |
| `invalid_output` | the final output wasn't JSON, or `Output.write!` was called twice |
| `result_too_large` | the final output was over 1 MiB |
| `response_too_large` | one System1 call returned more than 16 MiB of responses |
| `batch_too_large` | one `decide_all!` call had more than 256 requests or 16 MiB |
| `engine` | an internal interpreter or host failure |

Messages are UTF-8, without terminal colors, and limited to 8 KiB. Output written with `Output.write!` never mixes with diagnostics.

A failed decision is `Err(DecisionFailed({ kind, message }))` inside the program:

| `kind` | Meaning |
| --- | --- |
| `provider_not_configured` | no config file |
| `invalid_input` | bad or oversized request JSON |
| `call_limit_exceeded` | per-execution call budget used up |
| `input_budget_exceeded` | per-execution decision input budget used up |
| `authentication` | HTTP 401/403: check `api_key` |
| `http`, `timeout`, `transport` | other HTTP, timeout or network failures |
| `invalid_response` | response didn't match the questions |

Each decision has two independent per-execution budgets. Its request JSON is charged to `max_decision_input_total_mb` as soon as it fits the 1 MiB per-request limit, before it is validated, and stays charged whether the decision then fails or succeeds. One call is charged to `max_calls_per_execution` once the request validates, so invalid requests spend input bytes but no calls. In a batch, requests are admitted in order.

## Other ways to install

```sh
nix run github:davidabram/sistem-jedan -- --config ./config.toml   # run without installing
nix profile add .                                                  # from a local checkout
nix profile upgrade sistem-jedan                                   # upgrade
```

With NixOS or home-manager, add `inputs.sistem-jedan.url = "github:davidabram/sistem-jedan"` and install `inputs.sistem-jedan.packages.${pkgs.stdenv.hostPlatform.system}.default`. Then register the binary with `"$(command -v sistem-jedan)"`.

Don't register a `/nix/store/...` path from `./result`. It breaks after garbage collection.

## Development

```sh
nix develop        # or `direnv allow`
nix build          # binary in ./result
cargo fmt
cargo clippy       # pedantic lints enabled
cargo test
nix flake check    # builds the package, runs its tests and a stdio smoke test
nix fmt flake.nix
```

`nix build .#roc-system1` builds the interpreter from Roc 0.1.0 (pinned to commit `ee835686`) plus the System1 platform in `guest/`: a small patch to upstream `build.zig` and `runner.zig`, the Zig hosted-function glue in `system1.zig` and the Roc platform modules. Cargo embeds that file with `include_bytes!` from `ROC_SYSTEM1_WASM`, which the Nix package and the development shell set. Building outside them fails with a message saying so. The binary isn't committed and nothing is downloaded at runtime. The development shell also provides Zig 0.17.1 and the Roc 0.1.0 CLI for working on the guest; neither is part of the package.

MCP traffic goes over stdio, logs go to stderr, and the server exits when stdin closes. With `--http`, it runs until it gets SIGINT or SIGTERM.
