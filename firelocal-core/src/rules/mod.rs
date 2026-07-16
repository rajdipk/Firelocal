pub mod ast;
pub mod parser;

use crate::rules::ast::{RequestContext, Ruleset};
use crate::rules::parser::RulesParser;

pub struct RulesEngine {
    ruleset: Option<Ruleset>,
}

impl Default for RulesEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RulesEngine {
    pub fn new() -> Self {
        Self { ruleset: None }
    }

    pub fn is_empty(&self) -> bool {
        self.ruleset.is_none()
    }

    pub fn load_rules(&mut self, rules_str: &str) -> Result<(), String> {
        let mut parser = RulesParser::new(rules_str);
        let ruleset = parser.parse()?;
        self.ruleset = Some(ruleset);
        Ok(())
    }

    /// Evaluate `operation` (get, list, create, update, delete — or the
    /// umbrella ops read/write) against `path`. Deny by default: when rules
    /// are loaded, anything not explicitly allowed is rejected.
    pub fn evaluate(&self, path: &str, operation: &str, ctx: &RequestContext) -> bool {
        if let Some(ruleset) = &self.ruleset {
            return ruleset.is_allowed(path, operation, ctx);
        }
        false
    }
}
