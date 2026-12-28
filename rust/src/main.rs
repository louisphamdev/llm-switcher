use llm_switcher::{args, blindfold};

fn main() {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    let command = if argv.is_empty() { String::new() } else { argv.remove(0) };
    let args = args::Args::new(argv);
    let code = match command.as_str() {
        // The interceptor alone. The tests drive it next to the Node one to compare both.
        "blindfold" => blindfold::run(&args),
        "--version" | "version" => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!("usage: llm-switcher blindfold [--port N] [--gateway-port N] --config FILE --certs DIR --token-file FILE");
            2
        }
    };
    std::process::exit(code);
}
