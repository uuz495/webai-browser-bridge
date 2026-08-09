use std::io;
use std::process;

fn main() {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    if let Err(error) = executor::native_host::run(&mut stdin, &mut stdout) {
        eprintln!("webai-native-host: {error}");
        process::exit(1);
    }
}
