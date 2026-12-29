use super::Ty;
use anyhow::{Context, Result, ensure};

// Borrow source slices. Keep even the EOF sentinel in that allocation.
pub(super) fn lex(mut s: &str) -> Result<Vec<&str>> {
    let mut tokens = Vec::new();
    while !s.is_empty() {
        let b = s.as_bytes();
        if b[0].is_ascii_whitespace() {
            s = &s[1..];
            continue;
        }
        if s.starts_with("//") {
            s = &s[s.find('\n').unwrap_or(s.len())..];
            continue;
        }
        if s.starts_with("/*") {
            let (mut i, mut level) = (2, 1);
            while level > 0 {
                ensure!(i + 1 < b.len(), "unclosed block comment");
                match &b[i..i + 2] {
                    b"/*" => {
                        level += 1;
                        i += 2;
                    }
                    b"*/" => {
                        level -= 1;
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            s = &s[i..];
            continue;
        }
        let n = if b[0].is_ascii_alphanumeric() || b[0] == b'_' {
            b.iter()
                .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_')
                .count()
        } else if b[0] == b'"' {
            let mut i = 1;
            loop {
                match b.get(i).context("unterminated string")? {
                    b'"' => break i + 1,
                    b'\\' => i += 2,
                    _ => i += 1,
                }
            }
        } else {
            ensure!(
                b"(){}[];,:.!+-*/%&|^=<>".contains(&b[0]),
                "unsupported token"
            );
            [
                "<<=", ">>=", "->", "..", "==", "!=", "<=", ">=", "<<", ">>", "&&", "||", "+=",
                "-=", "*=", "/=", "%=", "&=", "|=", "^=",
            ]
            .into_iter()
            .find(|op| s.starts_with(*op))
            .map_or(1, str::len)
        };
        tokens.push(&s[..n]);
        s = &s[n..];
    }
    tokens.push(s);
    Ok(tokens)
}

pub(super) fn number(token: &str) -> Result<(u64, Option<Ty>)> {
    ensure!(
        token.as_bytes().first().is_some_and(u8::is_ascii_digit),
        "expected integer"
    );
    let (s, ty) = [("u32", Ty::U32), ("u64", Ty::U64), ("usize", Ty::Usize)]
        .into_iter()
        .find_map(|(suffix, ty)| token.strip_suffix(suffix).map(|s| (s, Some(ty))))
        .unwrap_or((token, None));
    let (digits, radix) = [("0x", 16), ("0o", 8), ("0b", 2)]
        .into_iter()
        .find_map(|(prefix, radix)| s.strip_prefix(prefix).map(|d| (d, radix)))
        .unwrap_or((s, 10));
    let value = if digits.contains('_') {
        u64::from_str_radix(&digits.replace('_', ""), radix)
    } else {
        u64::from_str_radix(digits, radix)
    }
    .context("invalid unsigned literal")?;
    ensure!(
        ty != Some(Ty::U32) || value <= u32::MAX as u64,
        "literal exceeds u32"
    );
    Ok((value, ty))
}
