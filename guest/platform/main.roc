platform ""
    requires {} { main! : () => Try({}, _) }
    exposes [System1, Output]
    packages {}
    provides { "main": main_for_host! }
    hosted {
        "roc_system1_decide": Host.decide!,
        "roc_system1_diagnostic": Host.diagnostic!,
        "roc_system1_write": Host.write!,
    }
    targets: {
        inputs_dir: "targets/",
        wasm32: { inputs: [app], output: Archive },
    }

import Host
import System1
import Output

main_for_host! : List(Str) => I32
main_for_host! = |_args|
    match main!() {
        Ok({}) => 0
        Err(error) => {
            Host.diagnostic!("Roc program failed: ${Str.inspect(error)}\n")
            1
        }
    }
