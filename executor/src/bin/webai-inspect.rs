use std::env;
use std::process;

fn main() {
    let code = executor::inspect::main(env::args().skip(1).collect());
    process::exit(code);
}
