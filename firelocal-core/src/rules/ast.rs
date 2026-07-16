use std::collections::HashMap;

/// Request-time context used when evaluating rule conditions.
#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    /// The authenticated user id (`request.auth.uid`), if any.
    pub auth_uid: Option<String>,
}

/// An operand inside a rule condition.
#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Bool(bool),
    Str(String),
    Null,
    /// `request.auth` — null when unauthenticated
    Auth,
    /// `request.auth.uid`
    AuthUid,
    /// A path variable captured by a `{name}` segment in a match pattern
    Var(String),
}

/// A parsed rule condition. Unsupported constructs are rejected at parse
/// time (load_rules fails) rather than silently evaluated to false.
#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    Const(bool),
    Eq(Operand, Operand),
    Ne(Operand, Operand),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
}

/// Value an operand resolves to during evaluation.
#[derive(Debug, Clone, PartialEq)]
enum Resolved {
    Str(String),
    Bool(bool),
    Null,
    /// `request.auth` when a user is signed in: non-null, but not a scalar.
    Present,
    /// An undefined variable. Comparisons involving it are always false
    /// (deny-safe), mirroring Firestore's error-means-deny behavior.
    Missing,
}

impl Operand {
    fn resolve(&self, ctx: &RequestContext, vars: &HashMap<String, String>) -> Resolved {
        match self {
            Operand::Bool(b) => Resolved::Bool(*b),
            Operand::Str(s) => Resolved::Str(s.clone()),
            Operand::Null => Resolved::Null,
            Operand::Auth => match ctx.auth_uid {
                Some(_) => Resolved::Present,
                None => Resolved::Null,
            },
            Operand::AuthUid => match &ctx.auth_uid {
                Some(uid) => Resolved::Str(uid.clone()),
                None => Resolved::Null,
            },
            Operand::Var(name) => match vars.get(name) {
                Some(v) => Resolved::Str(v.clone()),
                None => Resolved::Missing,
            },
        }
    }
}

impl Condition {
    pub fn evaluate(&self, ctx: &RequestContext, vars: &HashMap<String, String>) -> bool {
        match self {
            Condition::Const(b) => *b,
            Condition::Eq(a, b) => {
                let (a, b) = (a.resolve(ctx, vars), b.resolve(ctx, vars));
                if a == Resolved::Missing || b == Resolved::Missing {
                    return false;
                }
                a == b
            }
            Condition::Ne(a, b) => {
                let (a, b) = (a.resolve(ctx, vars), b.resolve(ctx, vars));
                if a == Resolved::Missing || b == Resolved::Missing {
                    return false;
                }
                a != b
            }
            Condition::And(a, b) => a.evaluate(ctx, vars) && b.evaluate(ctx, vars),
            Condition::Or(a, b) => a.evaluate(ctx, vars) || b.evaluate(ctx, vars),
            Condition::Not(inner) => !inner.evaluate(ctx, vars),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ruleset {
    pub service_name: String,
    pub match_block: MatchBlock,
}

#[derive(Debug, Clone)]
pub struct MatchBlock {
    pub path_pattern: String, // e.g. "/databases/{database}/documents"
    pub sub_matches: Vec<MatchBlock>,
    pub allow_statements: Vec<AllowStatement>,
}

#[derive(Debug, Clone)]
pub struct AllowStatement {
    pub operations: Vec<String>,
    pub condition: Condition,
}

/// True when an allow statement's operation list covers the requested
/// operation. `read` covers `get` and `list`; `write` covers `create`,
/// `update` and `delete`.
fn operation_covered(operations: &[String], op: &str) -> bool {
    operations.iter().any(|o| o == op)
        || (matches!(op, "get" | "list" | "read") && operations.iter().any(|o| o == "read"))
        || (matches!(op, "create" | "update" | "delete" | "write")
            && operations.iter().any(|o| o == "write"))
}

impl Ruleset {
    pub fn is_allowed(&self, path: &str, operation: &str, ctx: &RequestContext) -> bool {
        let vars = HashMap::new();
        self.match_block
            .matches_recursive(path, operation, ctx, &vars)
    }
}

impl MatchBlock {
    // Returns true if this block or any sub-block allows the operation on the path
    pub fn matches_recursive(
        &self,
        remaining_path: &str,
        operation: &str,
        ctx: &RequestContext,
        inherited_vars: &HashMap<String, String>,
    ) -> bool {
        // 1. Try to consume the current pattern from the remaining path
        if let Some((remainder, captured)) = self.consume_pattern(remaining_path) {
            let mut vars = inherited_vars.clone();
            vars.extend(captured);

            // 2. If exact match (remainder empty), check ALLOWS
            let is_exact = remainder.trim_matches('/').is_empty();
            if is_exact {
                for allow in &self.allow_statements {
                    if operation_covered(&allow.operations, operation)
                        && allow.condition.evaluate(ctx, &vars)
                    {
                        return true;
                    }
                }
            }

            // 3. Check sub-matches with the remainder
            for sub in &self.sub_matches {
                if sub.matches_recursive(remainder, operation, ctx, &vars) {
                    return true;
                }
            }
        }

        false
    }

    /// Attempt to consume this block's pattern from the start of `path`.
    /// On success returns the unconsumed remainder plus any `{var}` captures.
    fn consume_pattern<'a>(&self, path: &'a str) -> Option<(&'a str, HashMap<String, String>)> {
        let pattern_segments: Vec<&str> = self
            .path_pattern
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let path_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

        if path_segments.len() < pattern_segments.len() {
            return None;
        }

        let mut captured = HashMap::new();

        for (i, p_seg) in pattern_segments.iter().enumerate() {
            let doc_seg = path_segments[i];

            if p_seg.starts_with('{') && p_seg.ends_with('}') {
                let inner = &p_seg[1..p_seg.len() - 1];
                if let Some(name) = inner.strip_suffix("=**") {
                    // Recursive wildcard: captures the rest of the path and
                    // consumes everything.
                    let rest = path_segments[i..].join("/");
                    if !name.is_empty() {
                        captured.insert(name.to_string(), rest);
                    }
                    return Some(("", captured));
                }
                // Single-segment variable
                captured.insert(inner.to_string(), doc_seg.to_string());
                continue;
            }

            if *p_seg != doc_seg {
                return None;
            }
        }

        // Compute the remainder: skip the first `pattern_segments.len()`
        // non-empty segments of the original string.
        let consumed_count = pattern_segments.len();
        let p_bytes = path.as_bytes();
        let mut i = 0;

        // Skip leading slashes
        while i < p_bytes.len() && p_bytes[i] == b'/' {
            i += 1;
        }

        for _ in 0..consumed_count {
            while i < p_bytes.len() && p_bytes[i] != b'/' {
                i += 1;
            }
            while i < p_bytes.len() && p_bytes[i] == b'/' {
                i += 1;
            }
        }

        Some((&path[i..], captured))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(uid: Option<&str>) -> RequestContext {
        RequestContext {
            auth_uid: uid.map(String::from),
        }
    }

    #[test]
    fn auth_null_checks() {
        let cond = Condition::Ne(Operand::Auth, Operand::Null);
        assert!(cond.evaluate(&ctx(Some("u1")), &HashMap::new()));
        assert!(!cond.evaluate(&ctx(None), &HashMap::new()));
    }

    #[test]
    fn uid_matches_path_variable() {
        let cond = Condition::Eq(Operand::AuthUid, Operand::Var("userId".into()));
        let mut vars = HashMap::new();
        vars.insert("userId".to_string(), "alice".to_string());

        assert!(cond.evaluate(&ctx(Some("alice")), &vars));
        assert!(!cond.evaluate(&ctx(Some("bob")), &vars));
        assert!(!cond.evaluate(&ctx(None), &vars));
    }

    #[test]
    fn missing_variable_denies_both_eq_and_ne() {
        let vars = HashMap::new();
        let eq = Condition::Eq(Operand::AuthUid, Operand::Var("nope".into()));
        let ne = Condition::Ne(Operand::AuthUid, Operand::Var("nope".into()));
        assert!(!eq.evaluate(&ctx(Some("alice")), &vars));
        assert!(!ne.evaluate(&ctx(Some("alice")), &vars));
    }

    #[test]
    fn read_write_umbrellas() {
        let ops = vec!["read".to_string()];
        assert!(operation_covered(&ops, "get"));
        assert!(operation_covered(&ops, "list"));
        assert!(!operation_covered(&ops, "delete"));

        let ops = vec!["write".to_string()];
        assert!(operation_covered(&ops, "create"));
        assert!(operation_covered(&ops, "update"));
        assert!(operation_covered(&ops, "delete"));
        assert!(!operation_covered(&ops, "get"));
    }
}
