use anyhow::{Context, Result, bail, ensure};
use std::{collections::hash_map::RandomState, env, fmt::Write as _, hash::BuildHasher};
use zeroize::Zeroizing;

/// Untrusted names, URLs, paths and diagnostics are always single-line fields. Don't
/// let a peer (or a local filename) reflect credentials we have been given to print.
#[derive(Default)]
pub struct Ui {
    // Match credential substrings without retaining the credentials. The matcher is
    // independently salted for each invocation and never persisted or printed.
    salt: RandomState,
    tags: Vec<(usize, u64)>,
}
impl Ui {
    pub fn from_env() -> Self {
        let mut ui = Self::default();
        for key in ["SSYNC_PASSWORD", "SSYNC_NEW_PASSWORD"] {
            if let Ok(value) = env::var(key)
                && !value.is_empty()
            {
                ui.remember(&Zeroizing::new(value));
            }
        }
        ui
    }
    pub fn remember(&mut self, value: &str) {
        let tag = (value.len(), self.salt.hash_one(value.as_bytes()));
        if tag.0 != 0 && !self.tags.contains(&tag) {
            self.tags.push(tag);
        }
    }
    pub fn field(&self, text: &str) -> String {
        let mut rest = text;
        let mut out = String::new();
        while !rest.is_empty() {
            if let Some(&(len, _)) = self.tags.iter().find(|&&(len, tag)| {
                rest.get(..len)
                    .is_some_and(|p| self.salt.hash_one(p.as_bytes()) == tag)
            }) {
                out.push_str("[redacted]");
                rest = &rest[len..];
                continue;
            }
            let c = rest.chars().next().expect("nonempty");
            rest = &rest[c.len_utf8()..];
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\r' => out.push_str("\\r"),
                c if c.is_control() => {
                    let _ = write!(out, "\\u{{{:x}}}", c as u32);
                }
                c => out.push(c),
            }
        }
        out
    }
    pub fn password(
        &mut self,
        variable: &str,
        prompt: &str,
        confirm: bool,
    ) -> Result<Zeroizing<String>> {
        let pw = match env::var(variable) {
            Ok(s) => Zeroizing::new(s),
            Err(env::VarError::NotPresent) => {
                let s = Zeroizing::new(
                    rpassword::prompt_password(prompt)
                        .context("could not read password from terminal")?,
                );
                if confirm {
                    let again = Zeroizing::new(
                        rpassword::prompt_password("Confirm password: ")
                            .context("could not read password confirmation")?,
                    );
                    ensure!(s == again, "passwords do not match");
                }
                s
            }
            Err(env::VarError::NotUnicode(_)) => bail!("password must be UTF-8"),
        };
        self.remember(&pw);
        Ok(pw)
    }
}
