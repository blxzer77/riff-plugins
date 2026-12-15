mod doctor;
mod hook;
mod mcp;
mod setup;

pub const HELP: &str = "\
Usage: riff <command> [args...]

Commands:
  verify    Deterministic end-to-end verification & delivery gates (riff verify --help)
  contract  Acceptance contracts, scope guards, and anti-weakening checks (riff contract --help)
  web       Multi-provider web search and verbatim page fetch (riff web --help)
  mcp       Model Context Protocol (MCP) stdio JSON-RPC 2.0 server (riff mcp --help)
  doctor    Platform, toolchain, and multi-host readiness diagnostics (riff doctor --help)
  setup     Initialize $RIFF_HOME and global/project multi-agent hooks & MCP (riff setup --help)
  insights  Local verification & delivery-gate telemetry summary (riff insights --help)
  prompt    One global instructions file for every agent (riff prompt --help)
  init      Write a starting configuration (never overwrites)
  hook      Host-agent PreToolUse / SessionStart / Stop hook adapter (riff hook --help)
  --version Print the version

Configuration: $RIFF_HOME/config.json (default ~/.riff/config.json).
";

fn dispatch(args: Vec<String>) -> i32 {
    match args.first().map(String::as_str) {
        Some("web") => riff_web::cli::web::run(&args[1..]),
        Some("verify") => riff_verify::cli::run_verify_cli(args[1..].to_vec()),
        Some("contract") => riff_verify::cli::run_contract_cli(args[1..].to_vec()),
        Some("insights") => riff_verify::cli::run_insights_cli(args[1..].to_vec()),
        Some("mcp") => mcp::run(&args[1..]),
        Some("doctor") => doctor::run(&args[1..]),
        Some("setup") => setup::run(&args[1..]),
        Some("prompt") => riff_web::cli::prompt::run(&args[1..]),
        Some("init") => riff_web::cli::setup::init(&args[1..]),
        Some("hook") => hook::run(&args[1..]),
        Some("--version" | "-V") => {
            println!("riff {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("--help" | "-h" | "help") => {
            print!("{HELP}");
            0
        }
        Some(other) => {
            eprintln!("riff: unknown command `{other}`\n\n{HELP}");
            2
        }
        None => {
            eprint!("{HELP}");
            2
        }
    }
}

fn main() {
    riff_core::home::enable_process_env_home();
    std::process::exit(dispatch(std::env::args().skip(1).collect()));
}
