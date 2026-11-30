Host := [].{
    decide! : List(Str) => List(Try(Str, { kind : Str, message : Str }))
    diagnostic! : Str => {}
    write! : Str => U32
}
