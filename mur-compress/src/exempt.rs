//! Global auto-compression exemptions (`compress.yaml` `auto.exempt_tools`).
//!
//! Lives beside [`AutoCfg`] rather than inside `auto.rs`, which is near the
//! 800-line cap.

use crate::AutoCfg;

impl AutoCfg {
    /// True when `name` is listed in `exempt_tools`.
    ///
    /// Exact match on the full name the surface sees: a bare `fetch` entry
    /// exempts a tool literally called `fetch`, never `mcp__x__fetch`. That
    /// keeps one listing from silently widening to every server's tool of the
    /// same name.
    pub fn is_exempt(&self, name: &str) -> bool {
        self.exempt_tools.iter().any(|t| t == name)
    }
}

#[cfg(test)]
mod tests {
    use crate::CompressConfig;

    #[test]
    fn old_compress_yaml_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("compress.yaml"),
            "auto:\n  min_tokens: 900\n",
        )
        .unwrap();
        let cfg = CompressConfig::load(dir.path());
        assert_eq!(cfg.auto.min_tokens, 900);
        assert!(cfg.auto.exempt_tools.is_empty());
    }

    #[test]
    fn listed_name_is_exempt_exactly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("compress.yaml"),
            "auto:\n  exempt_tools:\n  - mcp__research__fetch\n  - fetch\n",
        )
        .unwrap();
        let auto = CompressConfig::load(dir.path()).auto;
        assert!(auto.is_exempt("mcp__research__fetch"));
        assert!(auto.is_exempt("fetch"));
        assert!(!auto.is_exempt("mcp__other__fetch"));
        assert!(!auto.is_exempt("mcp__research__fetch_all"));
    }

    #[test]
    fn bare_name_does_not_exempt_wire_name() {
        let auto = crate::AutoCfg {
            exempt_tools: vec!["fetch".into()],
            ..Default::default()
        };
        assert!(!auto.is_exempt("mcp__x__fetch"));
    }
}
