//! `riff init`: writes a starting `$RIFF_HOME/config.json` (never overwrites).

/// The template `riff init` writes. Every builtin provider is enabled by
/// default and reads `$RIFF_HOME/keys/<name>`; only what has no default is
/// spelled out.
pub const TEMPLATE: &str = r#"{
  "web": {
    "providers": {
      "searxng": { "enabled": false, "url": "http://127.0.0.1:8092" }
    },
    "fetchVia": "proxy"
  },
  "decision": {
    "enabled": true
  }
}
"#;

/// Keys riff can use, as files under `$RIFF_HOME/keys/`.
const KEY_NAMES: [&str; 7] = [
    "anysearch",
    "brave",
    "deepseek",
    "exa",
    "firecrawl",
    "tavily",
    "emrank",
];

const EXIT_OTHER: i32 = 1;
const EXIT_USAGE: i32 = 2;

/// `riff init`: writes the template unless a configuration exists, creates
/// `keys/`, and names the keys a previous nyan install could supply.
pub fn run(args: &[String]) -> i32 {
    if let Some(extra) = args.first() {
        if extra == "-h" || extra == "--help" {
            println!(
                "Usage: riff init\n\nWrites a starting $RIFF_HOME/config.json (never overwrites)."
            );
            return 0;
        }
        eprintln!("riff init: unexpected argument `{extra}`");
        return EXIT_USAGE;
    }
    let home = riff_core::home::riff_home();
    let config = riff_core::home::config_path();
    if let Err(error) = riff_core::home::ensure_private_dir(&home.join("keys")) {
        eprintln!(
            "riff init: cannot create {}: {error}",
            home.join("keys").display()
        );
        return EXIT_OTHER;
    }
    if config.exists() {
        println!("{} already exists; not overwritten.", config.display());
    } else {
        if let Err(error) = riff_core::home::write_private_new(&config, TEMPLATE) {
            eprintln!("riff init: cannot write {}: {error}", config.display());
            return EXIT_OTHER;
        }
        println!("Wrote {}.", config.display());
    }
    let missing = KEY_NAMES
        .iter()
        .filter(|name| !home.join("keys").join(name).exists())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return 0;
    }
    println!(
        "Put each provider's key in {}/<name> (mode 0600). Missing: {}.",
        home.join("keys").display(),
        missing
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(nyan) = riff_core::home::home_dir().map(|dir| dir.join(".nyan/keys")) {
        let found = missing
            .iter()
            .filter(|name| nyan.join(name).is_file())
            .collect::<Vec<_>>();
        if !found.is_empty() {
            let names = found
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
                .join(",");
            println!(
                "nyan has some of them; copy (not move) with:\n  for k in {{{names}}}; do install -m 600 {}/$k {}/$k; done",
                nyan.display(),
                home.join("keys").display()
            );
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome};

    #[test]
    fn the_template_is_a_valid_configuration() {
        riff_core::home::parse_config(TEMPLATE).unwrap();
    }

    #[test]
    fn init_writes_once_and_never_overwrites() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = TempHome::new("init");
        assert_eq!(run(&[]), 0);
        let config = home.path.join("config.json");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), TEMPLATE);
        std::fs::write(&config, "{}").unwrap();
        assert_eq!(run(&[]), 0);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "{}");
        assert!(home.path.join("keys").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_file(&config).unwrap();
            run(&[]);
            let mode = std::fs::metadata(&config).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
