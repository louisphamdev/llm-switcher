//! Command-line options in the form the Node build used: `--name value`.

pub struct Args(Vec<String>);

impl Args {
    pub fn new(argv: Vec<String>) -> Self {
        Self(argv)
    }

    /// A value that starts with `--` is the next flag, not the value of this one.
    pub fn get(&self, name: &str) -> Option<&str> {
        let flag = format!("--{name}");
        let i = self.0.iter().position(|a| *a == flag)?;
        self.0.get(i + 1).map(String::as_str).filter(|v| !v.is_empty() && !v.starts_with("--"))
    }

    /// The value after a one-letter flag, as `-p 3456`.
    pub fn short(&self, flag: &str) -> Option<&str> {
        let i = self.0.iter().position(|a| a == flag)?;
        self.0.get(i + 1).map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        let flag = format!("--{name}");
        self.0.contains(&flag)
    }

    /// The option, then the environment variable, then the fallback. A value that is not a port is ignored.
    pub fn port(&self, name: &str, env: &str, fallback: u16) -> u16 {
        let value = self.get(name).map(str::to_owned).or_else(|| std::env::var(env).ok());
        value.and_then(|v| parse_port(&v)).unwrap_or(fallback)
    }
}

pub fn parse_port(value: &str) -> Option<u16> {
    value.trim().parse::<u16>().ok().filter(|p| *p > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flag_is_never_read_as_a_value() {
        let a = Args::new(["--host", "--verbose", "--port", "70000", "--x", "1"].map(String::from).to_vec());
        assert_eq!(a.get("host"), None);
        assert!(a.has("verbose"));
        assert_eq!(a.port("port", "LLM_SWITCHER_NO_SUCH_VARIABLE", 3457), 3457);
        assert_eq!(a.get("x"), Some("1"));
    }
}
