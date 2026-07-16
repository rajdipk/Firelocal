use crate::rules::ast::{AllowStatement, Condition, MatchBlock, Operand, Ruleset};
use std::iter::Peekable;
use std::str::Chars;

const ALLOWED_OPERATIONS: &[&str] = &["read", "write", "get", "list", "create", "update", "delete"];

pub struct RulesParser<'a> {
    chars: Peekable<Chars<'a>>,
}

impl<'a> RulesParser<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            chars: input.chars().peekable(),
        }
    }

    // Grammar:
    //   ruleset   = [ "rules_version" "=" string ";" ]
    //               "service" "cloud.firestore" "{" match "}"
    //   match     = "match" path "{" ( match | allow )* "}"
    //   allow     = "allow" op ("," op)* [ ":" "if" condition ] ";"
    //   condition = or_expr
    //   or_expr   = and_expr ( "||" and_expr )*
    //   and_expr  = unary ( "&&" unary )*
    //   unary     = "!" unary | comparison
    //   compare   = operand [ ("==" | "!=") operand ]
    //   operand   = "true" | "false" | "null" | string | "(" or_expr ")"
    //             | "request.auth.uid" | "request.auth" | identifier

    pub fn parse(&mut self) -> Result<Ruleset, String> {
        self.skip_trivia();

        // Optional rules_version = '2';
        if self.check_keyword("rules_version") {
            self.expect("rules_version")?;
            self.skip_trivia();
            self.expect("=")?;
            self.skip_trivia();
            self.parse_string_literal()?;
            self.skip_trivia();
            self.expect(";")?;
            self.skip_trivia();
        }

        self.expect("service")?;
        self.skip_trivia();
        self.expect("cloud.firestore")?;
        self.skip_trivia();
        self.expect("{")?;

        let match_block = self.parse_match_block()?;

        self.skip_trivia();
        self.expect("}")?;

        Ok(Ruleset {
            service_name: "cloud.firestore".to_string(),
            match_block,
        })
    }

    fn parse_match_block(&mut self) -> Result<MatchBlock, String> {
        self.skip_trivia();
        self.expect("match")?;
        self.skip_trivia();

        let pattern = self.parse_path()?;

        self.skip_trivia();
        self.expect("{")?;

        let mut sub_matches = Vec::new();
        let mut allow_statements = Vec::new();

        loop {
            self.skip_trivia();
            if self.check_keyword("match") {
                sub_matches.push(self.parse_match_block()?);
            } else if self.check_keyword("allow") {
                allow_statements.push(self.parse_allow()?);
            } else if self.check("}") {
                self.expect("}")?;
                break;
            } else {
                return Err("Unexpected token in match block".to_string());
            }
        }

        Ok(MatchBlock {
            path_pattern: pattern,
            sub_matches,
            allow_statements,
        })
    }

    fn parse_allow(&mut self) -> Result<AllowStatement, String> {
        self.skip_trivia();
        self.expect("allow")?;
        self.skip_trivia();

        // Parse operations: read, write, ...
        let mut operations = Vec::new();
        loop {
            let op = self.parse_identifier()?;
            if !ALLOWED_OPERATIONS.contains(&op.as_str()) {
                return Err(format!(
                    "Unknown operation '{}' in allow statement (supported: {})",
                    op,
                    ALLOWED_OPERATIONS.join(", ")
                ));
            }
            operations.push(op);
            self.skip_trivia();
            if self.check(",") {
                self.expect(",")?;
                self.skip_trivia();
            } else {
                break;
            }
        }

        // Optional condition. `allow read;` means allow unconditionally.
        let condition = if self.check(":") {
            self.expect(":")?;
            self.skip_trivia();
            self.expect("if")?;
            self.skip_trivia();
            let cond = self.parse_or_expr()?;
            self.skip_trivia();
            cond
        } else {
            Condition::Const(true)
        };

        self.expect(";")?;

        Ok(AllowStatement {
            operations,
            condition,
        })
    }

    // ---- Condition expression parsing ----

    fn parse_or_expr(&mut self) -> Result<Condition, String> {
        let mut left = self.parse_and_expr()?;
        loop {
            self.skip_trivia();
            if self.check("||") {
                self.expect("||")?;
                self.skip_trivia();
                let right = self.parse_and_expr()?;
                left = Condition::Or(Box::new(left), Box::new(right));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_and_expr(&mut self) -> Result<Condition, String> {
        let mut left = self.parse_unary()?;
        loop {
            self.skip_trivia();
            if self.check("&&") {
                self.expect("&&")?;
                self.skip_trivia();
                let right = self.parse_unary()?;
                left = Condition::And(Box::new(left), Box::new(right));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_unary(&mut self) -> Result<Condition, String> {
        self.skip_trivia();
        if self.check("!") && !self.check("!=") {
            self.expect("!")?;
            let inner = self.parse_unary()?;
            return Ok(Condition::Not(Box::new(inner)));
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Condition, String> {
        self.skip_trivia();

        if self.check("(") {
            self.expect("(")?;
            let inner = self.parse_or_expr()?;
            self.skip_trivia();
            self.expect(")")?;
            return Ok(inner);
        }

        let left = self.parse_operand()?;
        self.skip_trivia();

        if self.check("==") {
            self.expect("==")?;
            self.skip_trivia();
            let right = self.parse_operand()?;
            return Ok(Condition::Eq(left, right));
        }
        if self.check("!=") {
            self.expect("!=")?;
            self.skip_trivia();
            let right = self.parse_operand()?;
            return Ok(Condition::Ne(left, right));
        }

        // A bare operand is only a valid condition if it is a boolean literal.
        match left {
            Operand::Bool(b) => Ok(Condition::Const(b)),
            other => Err(format!(
                "Unsupported bare condition operand {:?}; expected a comparison or boolean literal",
                other
            )),
        }
    }

    fn parse_operand(&mut self) -> Result<Operand, String> {
        self.skip_trivia();

        if let Some(&c) = self.chars.peek() {
            if c == '\'' || c == '"' {
                return Ok(Operand::Str(self.parse_string_literal()?));
            }
        }

        // Dotted identifier path (request.auth.uid, userId, true, null...)
        let ident = self.parse_dotted_identifier()?;
        match ident.as_str() {
            "true" => Ok(Operand::Bool(true)),
            "false" => Ok(Operand::Bool(false)),
            "null" => Ok(Operand::Null),
            "request.auth" => Ok(Operand::Auth),
            "request.auth.uid" => Ok(Operand::AuthUid),
            other => {
                if other.contains('.') {
                    Err(format!(
                        "Unsupported expression '{}' in rule condition (supported: true, false, \
                         null, string literals, request.auth, request.auth.uid, path variables)",
                        other
                    ))
                } else {
                    Ok(Operand::Var(other.to_string()))
                }
            }
        }
    }

    fn parse_string_literal(&mut self) -> Result<String, String> {
        let quote = match self.chars.next() {
            Some(c @ ('\'' | '"')) => c,
            other => return Err(format!("Expected string literal, found {:?}", other)),
        };
        let mut s = String::new();
        for c in self.chars.by_ref() {
            if c == quote {
                return Ok(s);
            }
            s.push(c);
        }
        Err("Unterminated string literal".to_string())
    }

    fn parse_dotted_identifier(&mut self) -> Result<String, String> {
        let mut s = String::new();
        while let Some(&c) = self.chars.peek() {
            if c.is_alphanumeric() || c == '_' || c == '.' {
                s.push(c);
                self.chars.next();
            } else {
                break;
            }
        }
        if s.is_empty() {
            return Err("Expected identifier in rule condition".to_string());
        }
        Ok(s)
    }

    // ---- Low-level helpers ----

    fn parse_path(&mut self) -> Result<String, String> {
        // Read until whitespace or {... but keep {var} segments intact:
        // stop only at whitespace (patterns contain no spaces).
        let mut s = String::new();
        while let Some(&c) = self.chars.peek() {
            if c.is_whitespace() {
                break;
            }
            s.push(c);
            self.chars.next();
        }
        if s.is_empty() {
            return Err("Expected path pattern after 'match'".to_string());
        }
        Ok(s)
    }

    fn parse_identifier(&mut self) -> Result<String, String> {
        let mut s = String::new();
        while let Some(&c) = self.chars.peek() {
            if c.is_alphabetic() || c == '_' {
                s.push(c);
                self.chars.next();
            } else {
                break;
            }
        }
        if s.is_empty() {
            return Err("Expected identifier".to_string());
        }
        Ok(s)
    }

    fn expect(&mut self, s: &str) -> Result<(), String> {
        for expected_char in s.chars() {
            if let Some(c) = self.chars.next() {
                if c != expected_char {
                    return Err(format!("Expected '{}', found '{}'", expected_char, c));
                }
            } else {
                return Err(format!("Expected '{}', found EOF", expected_char));
            }
        }
        Ok(())
    }

    fn check(&mut self, s: &str) -> bool {
        let mut iter = self.chars.clone();
        for expected_char in s.chars() {
            if iter.next() != Some(expected_char) {
                return false;
            }
        }
        true
    }

    /// Like `check`, but requires a word boundary after the keyword so that
    /// e.g. "matches" does not register as the keyword "match".
    fn check_keyword(&mut self, s: &str) -> bool {
        let mut iter = self.chars.clone();
        for expected_char in s.chars() {
            if iter.next() != Some(expected_char) {
                return false;
            }
        }
        match iter.next() {
            Some(c) => !(c.is_alphanumeric() || c == '_'),
            None => true,
        }
    }

    /// Skip whitespace and `//` line comments.
    fn skip_trivia(&mut self) {
        loop {
            let mut advanced = false;
            while let Some(&c) = self.chars.peek() {
                if c.is_whitespace() {
                    self.chars.next();
                    advanced = true;
                } else {
                    break;
                }
            }
            if self.check("//") {
                for c in self.chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                advanced = true;
            }
            if !advanced {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::ast::RequestContext;

    fn ctx(uid: Option<&str>) -> RequestContext {
        RequestContext {
            auth_uid: uid.map(String::from),
        }
    }

    #[test]
    fn parses_rules_version_header_and_comments() {
        let rules = r#"
            rules_version = '2';
            // top-level comment
            service cloud.firestore {
                match /databases/{database}/documents {
                    // per-doc rule
                    match /{document=**} {
                        allow read, write: if true;
                    }
                }
            }
        "#;
        let ruleset = RulesParser::new(rules).parse().unwrap();
        assert!(ruleset.is_allowed(
            "/databases/(default)/documents/users/alice",
            "get",
            &ctx(None)
        ));
    }

    #[test]
    fn auth_condition_enforced() {
        let rules = r#"
            service cloud.firestore {
                match /databases/{database}/documents {
                    match /users/{userId} {
                        allow read: if request.auth != null;
                        allow write: if request.auth.uid == userId;
                    }
                }
            }
        "#;
        let ruleset = RulesParser::new(rules).parse().unwrap();
        let path = "/databases/(default)/documents/users/alice";

        assert!(!ruleset.is_allowed(path, "get", &ctx(None)));
        assert!(ruleset.is_allowed(path, "get", &ctx(Some("bob"))));

        assert!(ruleset.is_allowed(path, "update", &ctx(Some("alice"))));
        assert!(!ruleset.is_allowed(path, "update", &ctx(Some("bob"))));
        assert!(!ruleset.is_allowed(path, "update", &ctx(None)));
    }

    #[test]
    fn boolean_operators() {
        let rules = r#"
            service cloud.firestore {
                match /databases/{database}/documents {
                    match /posts/{postId} {
                        allow read: if true || false;
                        allow write: if request.auth != null && request.auth.uid == 'admin';
                    }
                }
            }
        "#;
        let ruleset = RulesParser::new(rules).parse().unwrap();
        let path = "/databases/(default)/documents/posts/p1";

        assert!(ruleset.is_allowed(path, "list", &ctx(None)));
        assert!(ruleset.is_allowed(path, "create", &ctx(Some("admin"))));
        assert!(!ruleset.is_allowed(path, "create", &ctx(Some("alice"))));
    }

    #[test]
    fn unsupported_condition_fails_at_load() {
        let rules = r#"
            service cloud.firestore {
                match /databases/{database}/documents {
                    match /{document=**} {
                        allow read: if resource.data.owner == request.auth.uid;
                    }
                }
            }
        "#;
        assert!(RulesParser::new(rules).parse().is_err());
    }

    #[test]
    fn allow_without_condition_is_unconditional() {
        let rules = r#"
            service cloud.firestore {
                match /databases/{database}/documents {
                    match /{document=**} {
                        allow read;
                    }
                }
            }
        "#;
        let ruleset = RulesParser::new(rules).parse().unwrap();
        assert!(ruleset.is_allowed("/databases/(default)/documents/x/y", "get", &ctx(None)));
        assert!(!ruleset.is_allowed("/databases/(default)/documents/x/y", "create", &ctx(None)));
    }
}
