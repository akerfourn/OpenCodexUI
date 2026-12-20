fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["version", "--format", template] if template.contains(".Server.APIVersion") => {
            println!(r#"{{"clientVersion":"fixture","serverVersion":"fixture-server","serverApiVersion":"1.0"}}"#);
        }
        ["container", "ls", "--all", "--no-trunc", "--format", "json"] => {
            println!(r#"{{"ID":"fixture-container","Names":"fixture","Image":"fixture-image","State":"running","Status":"Up","Ports":""}}"#);
        }
        ["container", "start" | "stop" | "restart", "fixture-container"] => {
            println!("fixture-container");
        }
        ["container", "logs", "--tail", "10", "fixture-container"] => {
            print!("earlier{}🐈", "a".repeat(250_002));
            eprint!("fixture error stream");
        }
        _ => {
            eprintln!("Unexpected Docker fixture arguments.");
            std::process::exit(2);
        }
    }
}
