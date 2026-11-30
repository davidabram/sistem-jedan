import Host

System1 := [].{
    decide! : Str => Try(Str, [DecisionFailed({ kind : Str, message : Str })])
    decide! = |request| {
        match Host.decide!([request]) {
            [decision] => decision.map_err(|error| DecisionFailed(error))
            _ => crash "System1 returned the wrong number of decisions"
        }
    }

    decide_all! : List(Str) => List(Try(Str, [DecisionFailed({ kind : Str, message : Str })]))
    decide_all! = |requests| Host.decide!(requests).map(|decision| decision.map_err(|error| DecisionFailed(error)))
}
