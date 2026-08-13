//! Derivations: the build recipe, serialised in Nix's ATerm dialect.
//!
//! A `.drv` file is the counterpart to a NAR. Where a NAR holds *what was
//! built*, a derivation holds *how to build it*: the builder executable, its
//! arguments, the environment, the target platform, and the inputs — both other
//! derivations (which must be built first) and plain store paths.
//!
//! The on-disk form is a single line of ATerm:
//!
//! ```text
//! Derive( [ (outName, outPath, hashAlgo, hash), … ]
//!       , [ (inputDrvPath, [ outputName, … ]), … ]
//!       , [ inputSrcPath, … ]
//!       , platform
//!       , builder
//!       , [ arg, … ]
//!       , [ (envName, envValue), … ] )
//! ```
//!
//! Sending a derivation plus the NARs of its input closure is exactly what it
//! takes to let another machine reproduce a build — which is the wire payload
//! `lmm` ships between peers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::store_path::StorePath;

/// One output of a derivation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    /// Output name — `out`, `dev`, `man`, …
    pub name: String,
    /// The store path this output will occupy. Empty for floating
    /// content-addressed derivations, whose path is only known after building.
    pub path: Option<StorePath>,
    /// Hash algorithm for fixed-output derivations (e.g. `sha256`, `r:sha256`).
    pub hash_algo: Option<String>,
    /// Expected hash for fixed-output derivations.
    pub hash: Option<String>,
}

impl Output {
    /// Whether this is a fixed-output derivation, i.e. one permitted network
    /// access because its result is pinned by hash.
    pub fn is_fixed_output(&self) -> bool {
        self.hash.is_some() && self.hash_algo.is_some()
    }
}

/// A parsed derivation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derivation {
    pub outputs: Vec<Output>,
    /// Input derivations, mapped to the specific outputs of theirs we need.
    pub input_drvs: BTreeMap<StorePath, Vec<String>>,
    /// Input store paths that are already built (sources, patches, scripts).
    pub input_srcs: Vec<StorePath>,
    /// The Nix system double this must be built on, e.g. `x86_64-linux`.
    pub platform: String,
    /// Absolute path to the builder executable.
    pub builder: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Derivation {
    /// Parse a derivation from its ATerm representation.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let mut p = Parser::new(input);
        let drv = p.parse_derivation()?;
        p.skip_trailing_whitespace();
        if !p.at_end() {
            return Err(Error::DrvParse(format!(
                "trailing data at byte {}",
                p.pos()
            )));
        }
        Ok(drv)
    }

    /// Re-serialise to ATerm.
    ///
    /// This is byte-exact with what Nix writes, which matters: a derivation's
    /// store path is the hash of this text, so any deviation would change its
    /// identity.
    pub fn to_aterm(&self) -> String {
        let mut s = String::from("Derive([");
        for (i, o) in self.outputs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            write_quoted(&mut s, &o.name);
            s.push(',');
            write_quoted(&mut s, o.path.as_ref().map(|p| p.as_str()).unwrap_or(""));
            s.push(',');
            write_quoted(&mut s, o.hash_algo.as_deref().unwrap_or(""));
            s.push(',');
            write_quoted(&mut s, o.hash.as_deref().unwrap_or(""));
            s.push(')');
        }
        s.push_str("],[");
        for (i, (drv, outs)) in self.input_drvs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            write_quoted(&mut s, drv.as_str());
            s.push_str(",[");
            for (j, o) in outs.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                write_quoted(&mut s, o);
            }
            s.push_str("])");
        }
        s.push_str("],[");
        for (i, src) in self.input_srcs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            write_quoted(&mut s, src.as_str());
        }
        s.push_str("],");
        write_quoted(&mut s, &self.platform);
        s.push(',');
        write_quoted(&mut s, &self.builder);
        s.push_str(",[");
        for (i, a) in self.args.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            write_quoted(&mut s, a);
        }
        s.push_str("],[");
        for (i, (k, v)) in self.env.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('(');
            write_quoted(&mut s, k);
            s.push(',');
            write_quoted(&mut s, v);
            s.push(')');
        }
        s.push_str("])");
        s
    }

    /// Look up an output by name.
    pub fn output(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|o| o.name == name)
    }

    /// Whether the derivation is fixed-output, and therefore allowed network
    /// access during the build.
    ///
    /// This matters for remote execution: a fixed-output derivation is the only
    /// kind whose result we can verify independently of who ran it, since the
    /// expected hash is part of the recipe.
    pub fn is_fixed_output(&self) -> bool {
        self.outputs.len() == 1 && self.outputs[0].is_fixed_output()
    }

    /// The `requiredSystemFeatures` the builder must provide — `big-parallel`,
    /// `kvm`, `benchmark`, `cuda`, and so on.
    ///
    /// `lmm` matches these against advertised peer capabilities when choosing
    /// where to schedule a build.
    pub fn required_system_features(&self) -> Vec<String> {
        self.env
            .get("requiredSystemFeatures")
            .map(|v| v.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// Every store path this derivation depends on, both derivations and
    /// sources. This is the closure that must be present on a builder before
    /// the derivation can run.
    pub fn input_paths(&self) -> Vec<StorePath> {
        self.input_drvs
            .keys()
            .chain(self.input_srcs.iter())
            .cloned()
            .collect()
    }
}

// -----------------------------------------------------------------------------
// Parser
// -----------------------------------------------------------------------------

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s: s.as_bytes(),
            i: 0,
        }
    }

    fn pos(&self) -> usize {
        self.i
    }

    fn at_end(&self) -> bool {
        self.i >= self.s.len()
    }

    fn skip_trailing_whitespace(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn err<T>(&self, msg: impl Into<String>) -> Result<T, Error> {
        Err(Error::DrvParse(format!(
            "{} at byte {}",
            msg.into(),
            self.i
        )))
    }

    fn expect(&mut self, c: u8) -> Result<(), Error> {
        if self.i < self.s.len() && self.s[self.i] == c {
            self.i += 1;
            Ok(())
        } else {
            let found = if self.i < self.s.len() {
                (self.s[self.i] as char).to_string()
            } else {
                "end of input".to_string()
            };
            self.err(format!("expected {:?}, found {:?}", c as char, found))
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn expect_literal(&mut self, lit: &str) -> Result<(), Error> {
        if self.s[self.i..].starts_with(lit.as_bytes()) {
            self.i += lit.len();
            Ok(())
        } else {
            self.err(format!("expected {lit:?}"))
        }
    }

    /// Parse a quoted ATerm string, resolving escapes.
    fn parse_string(&mut self) -> Result<String, Error> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let c = match self.peek() {
                Some(c) => c,
                None => return self.err("unterminated string"),
            };
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = match self.peek() {
                        Some(e) => e,
                        None => return self.err("unterminated escape"),
                    };
                    self.i += 1;
                    out.push(match e {
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        // Nix escapes only `"` and `\` beyond the three above;
                        // anything else passes through as itself.
                        other => other as char,
                    });
                }
                // Multi-byte UTF-8 arrives one byte at a time here, so collect
                // raw bytes and let the sequence reassemble below.
                other => {
                    // Fast path for ASCII; otherwise gather the continuation
                    // bytes so the char is not split.
                    if other < 0x80 {
                        out.push(other as char);
                    } else {
                        let start = self.i - 1;
                        let len = utf8_len(other);
                        if start + len > self.s.len() {
                            return self.err("truncated UTF-8 sequence");
                        }
                        let seq = &self.s[start..start + len];
                        match std::str::from_utf8(seq) {
                            Ok(valid) => out.push_str(valid),
                            Err(_) => return self.err("invalid UTF-8 in string"),
                        }
                        self.i = start + len;
                    }
                }
            }
        }
        Ok(out)
    }

    fn parse_store_path(&mut self) -> Result<StorePath, Error> {
        let raw = self.parse_string()?;
        StorePath::new(raw)
    }

    /// Parse a bracketed, comma-separated list.
    fn parse_list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        self.expect(b'[')?;
        let mut out = Vec::new();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(out);
        }
        loop {
            out.push(item(self)?);
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                _ => return self.err("expected ',' or ']' in list"),
            }
        }
        Ok(out)
    }

    fn parse_derivation(&mut self) -> Result<Derivation, Error> {
        // Reject the experimental dynamic-derivations envelope explicitly
        // rather than failing with a confusing token error.
        if self.s.starts_with(b"DrvWithVersion") {
            return self.err(
                "DrvWithVersion (experimental dynamic derivations) is not supported; \
                 build with the classic derivation format",
            );
        }
        self.expect_literal("Derive(")?;

        // 1. outputs
        let outputs = self.parse_list(|p| {
            p.expect(b'(')?;
            let name = p.parse_string()?;
            p.expect(b',')?;
            let path_raw = p.parse_string()?;
            p.expect(b',')?;
            let hash_algo = p.parse_string()?;
            p.expect(b',')?;
            let hash = p.parse_string()?;
            p.expect(b')')?;

            // A floating content-addressed output leaves the path empty; it is
            // only resolved once the build has produced something to hash.
            let path = if path_raw.is_empty() {
                None
            } else {
                Some(StorePath::new(path_raw)?)
            };
            Ok(Output {
                name,
                path,
                hash_algo: non_empty(hash_algo),
                hash: non_empty(hash),
            })
        })?;
        self.expect(b',')?;

        // 2. input derivations
        let input_drv_list = self.parse_list(|p| {
            p.expect(b'(')?;
            let drv = p.parse_store_path()?;
            p.expect(b',')?;
            let outs = p.parse_list(|q| q.parse_string())?;
            p.expect(b')')?;
            Ok((drv, outs))
        })?;
        let input_drvs: BTreeMap<_, _> = input_drv_list.into_iter().collect();
        self.expect(b',')?;

        // 3. input sources
        let input_srcs = self.parse_list(|p| p.parse_store_path())?;
        self.expect(b',')?;

        // 4. platform, 5. builder
        let platform = self.parse_string()?;
        self.expect(b',')?;
        let builder = self.parse_string()?;
        self.expect(b',')?;

        // 6. builder arguments
        let args = self.parse_list(|p| p.parse_string())?;
        self.expect(b',')?;

        // 7. environment
        let env_list = self.parse_list(|p| {
            p.expect(b'(')?;
            let k = p.parse_string()?;
            p.expect(b',')?;
            let v = p.parse_string()?;
            p.expect(b')')?;
            Ok((k, v))
        })?;
        let env: BTreeMap<_, _> = env_list.into_iter().collect();

        self.expect(b')')?;

        Ok(Derivation {
            outputs,
            input_drvs,
            input_srcs,
            platform,
            builder,
            args,
            env,
        })
    }
}

/// Length in bytes of a UTF-8 sequence given its leading byte.
fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        // Continuation or invalid byte; consume one so parsing terminates.
        _ => 1,
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

fn write_quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A miniature but structurally complete derivation.
    const SIMPLE: &str = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-hello","","")],[("/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-bash-5.2.drv",["out"])],["/nix/store/hh9gs0nvsqjfhbvwnr08fpd0kzsb2jfz-builder.sh"],"x86_64-linux","/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-bash-5.2/bin/bash",["-e","builder.sh"],[("name","hello"),("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-hello"),("system","x86_64-linux")])"#;

    #[test]
    fn parses_a_simple_derivation() {
        let d = Derivation::parse(SIMPLE).unwrap();

        assert_eq!(d.platform, "x86_64-linux");
        assert_eq!(d.args, vec!["-e", "builder.sh"]);
        assert!(d.builder.ends_with("/bin/bash"));

        assert_eq!(d.outputs.len(), 1);
        let out = d.output("out").unwrap();
        assert_eq!(out.path.as_ref().unwrap().name(), "hello");
        assert!(!out.is_fixed_output());

        assert_eq!(d.input_drvs.len(), 1);
        assert_eq!(d.input_srcs.len(), 1);
        assert_eq!(d.input_paths().len(), 2);
        assert_eq!(d.env.get("name").unwrap(), "hello");
    }

    #[test]
    fn aterm_serialisation_is_byte_exact() {
        // Round-tripping must reproduce the input exactly: the derivation's
        // own store path is the hash of this text.
        let d = Derivation::parse(SIMPLE).unwrap();
        assert_eq!(d.to_aterm(), SIMPLE);
    }

    #[test]
    fn handles_escapes_in_environment_values() {
        let src = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"x86_64-linux","/bin/sh",[],[("script","line1\nline2\t\"quoted\"\\done")])"#;
        let d = Derivation::parse(src).unwrap();
        assert_eq!(
            d.env.get("script").unwrap(),
            "line1\nline2\t\"quoted\"\\done"
        );
        assert_eq!(d.to_aterm(), src);
    }

    #[test]
    fn handles_multibyte_utf8() {
        let src = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"x86_64-linux","/bin/sh",[],[("desc","héllo — 世界 🚀")])"#;
        let d = Derivation::parse(src).unwrap();
        assert_eq!(d.env.get("desc").unwrap(), "héllo — 世界 🚀");
        assert_eq!(d.to_aterm(), src);
    }

    #[test]
    fn detects_fixed_output_derivations() {
        let src = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-src","sha256","1lcnfn2nnzr7bqpq0jq8pjhfsqpb5b0f5xzvxk9rvmqxvqi6c8pq")],[],[],"x86_64-linux","/bin/sh",[],[])"#;
        let d = Derivation::parse(src).unwrap();
        assert!(d.is_fixed_output());
        assert_eq!(
            d.output("out").unwrap().hash_algo.as_deref(),
            Some("sha256")
        );
    }

    #[test]
    fn extracts_required_system_features() {
        let src = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"x86_64-linux","/bin/sh",[],[("requiredSystemFeatures","big-parallel cuda")])"#;
        let d = Derivation::parse(src).unwrap();
        assert_eq!(d.required_system_features(), vec!["big-parallel", "cuda"]);
    }

    #[test]
    fn handles_floating_content_addressed_outputs() {
        // A floating CA derivation has no output path until it is built.
        let src = r#"Derive([("out","","r:sha256","")],[],[],"x86_64-linux","/bin/sh",[],[])"#;
        let d = Derivation::parse(src).unwrap();
        assert!(d.output("out").unwrap().path.is_none());
        assert_eq!(d.to_aterm(), src);
    }

    #[test]
    fn handles_empty_lists() {
        let src = r#"Derive([],[],[],"x86_64-linux","/bin/sh",[],[])"#;
        let d = Derivation::parse(src).unwrap();
        assert!(d.outputs.is_empty());
        assert!(d.input_drvs.is_empty());
        assert_eq!(d.to_aterm(), src);
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "",
            "NotADerivation()",
            r#"Derive([("out","/nix/store/x","",""#,
            // Trailing junk after a complete derivation.
            &format!("{SIMPLE}garbage"),
        ] {
            assert!(Derivation::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn rejects_dynamic_derivations_with_a_clear_message() {
        let err = Derivation::parse(r#"DrvWithVersion("xp-dynamic-derivations",[]"#).unwrap_err();
        assert!(
            err.to_string().contains("DrvWithVersion"),
            "message should name the format: {err}"
        );
    }
}
