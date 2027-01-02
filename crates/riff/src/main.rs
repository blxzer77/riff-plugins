mod doctor;
mod hook;
mod init;
mod mcp;
mod policy;
mod prompt;
mod setup;

pub const HELP: &str = "\
Usage: riff <command> [args...]

Commands:
  verify    Deterministic end-to-end verification & delivery gates (riff verify --help)
  observe   Query read-only runtime logs, browser reports & observability sources (riff observe --help)
  contract  Acceptance contracts, scope guards, and anti-weakening checks (riff contract --help)
  web       Multi-provider web search and verbatim page fetch (riff web --help)
  mcp       Model Context Protocol (MCP) stdio JSON-RPC 2.0 server (riff mcp --help)
  doctor    Platform, toolchain, and multi-host readiness diagnostics (riff doctor --help)
  setup     Initialize $RIFF_HOME and global/project multi-agent hooks & MCP (riff setup --help)
  insights  Local verification & delivery-gate telemetry summary (riff insights --help)
  policy    Host-only Autonomy Governor status, leases, revocation, and checks (riff policy --help)
  approve   Grant a human approval or scoped capability lease (riff approve --help)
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
        Some("observe") => riff_verify::cli::run_observe(&args[1..]),
        Some("contract") => riff_verify::cli::run_contract_cli(args[1..].to_vec()),
        Some("insights") => riff_verify::cli::run_insights_cli(args[1..].to_vec()),
        Some("mcp") => mcp::run(&args[1..]),
        Some("doctor") => doctor::run(&args[1..]),
        Some("setup") => setup::run(&args[1..]),
        Some("policy") => policy::run_policy(&args[1..]),
        Some("approve") => policy::run_approve(&args[1..]),
        Some("prompt") => prompt::run(&args[1..]),
        Some("init") => init::run(&args[1..]),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn dispatches_top_level_help_version_and_rejects_unknown_commands() {
        assert_eq!(dispatch(args(&["web", "--help"])), 0);
        assert_eq!(dispatch(args(&["web", "fetch"])), 2);
        assert_eq!(dispatch(args(&["observe", "--help"])), 0);
        assert_eq!(dispatch(args(&["observe", "--unknown"])), 2);
        assert_eq!(dispatch(args(&["verify", "canary", "--help"])), 0);
        assert_eq!(dispatch(args(&["verify", "observe", "--help"])), 0);
        assert_eq!(dispatch(args(&["prompt", "--help"])), 0);
        assert_eq!(dispatch(args(&["prompt"])), 2);
        assert_eq!(dispatch(args(&["policy", "--help"])), 0);
        assert_eq!(dispatch(args(&["policy"])), 2);
        assert_eq!(dispatch(args(&["approve", "--help"])), 0);
        assert_eq!(dispatch(args(&["approve"])), 2);
        assert_eq!(dispatch(args(&["init", "--help"])), 0);
        assert_eq!(dispatch(args(&["--version"])), 0);
        assert_eq!(dispatch(args(&["--help"])), 0);
        assert_eq!(dispatch(args(&["nope"])), 2);
        assert_eq!(dispatch(Vec::new()), 2);
    }
}
