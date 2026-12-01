import Host

Output := [].{
    write! : Str => Try({}, [OutputNotJson, OutputTooLarge])
    write! = |json| {
        match Host.write!(json) {
            0 => Ok({})
            1 => Err(OutputNotJson)
            _ => Err(OutputTooLarge)
        }
    }
}
