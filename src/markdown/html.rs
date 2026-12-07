//! A tiny, forgiving HTML tokenizer — enough for the HTML commonly found in
//! READMEs (`<img>`, `<p align="center">`, `<br>`, `<a>`, `<b>`, `<h1>`, ...).

#[derive(Debug, PartialEq)]
pub enum Token {
    Open {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
    },
    Close(String),
    Text(String),
}

impl Token {
    pub fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
        attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

pub fn tokenize(s: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    let mut text_start = 0;
    while i < b.len() {
        if b[i] == b'<' {
            if s[i..].starts_with("<!--") {
                push_text(&mut out, &s[text_start..i]);
                let end = s[i + 4..]
                    .find("-->")
                    .map(|e| i + 4 + e + 3)
                    .unwrap_or(b.len());
                i = end;
                text_start = i;
                continue;
            }
            if let Some((tok, len)) = parse_tag(&s[i..]) {
                push_text(&mut out, &s[text_start..i]);
                i += len;
                // raw text elements: their content is never shown
                if let Token::Open {
                    name,
                    self_closing: false,
                    ..
                } = &tok
                {
                    if name == "script" || name == "style" {
                        let close = format!("</{name}");
                        i += s[i..]
                            .to_ascii_lowercase()
                            .find(&close)
                            .unwrap_or(b.len() - i);
                    }
                }
                out.push(tok);
                text_start = i;
                continue;
            }
        }
        i += 1;
    }
    push_text(&mut out, &s[text_start..]);
    out
}

fn push_text(out: &mut Vec<Token>, t: &str) {
    if !t.is_empty() {
        out.push(Token::Text(htmlize::unescape(t).into_owned()));
    }
}

fn parse_tag(s: &str) -> Option<(Token, usize)> {
    let end = find_tag_end(s)?;
    let inner = &s[1..end];
    if let Some(name) = inner.strip_prefix('/') {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        return Some((Token::Close(name), end + 1));
    }
    let self_closing = inner.trim_end().ends_with('/');
    let inner = inner.trim_end().trim_end_matches('/');
    let name_end = inner
        .find(|c: char| c.is_whitespace())
        .unwrap_or(inner.len());
    let name = inner[..name_end].to_ascii_lowercase();
    if name.is_empty()
        || !name.chars().next()?.is_ascii_alphabetic()
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    let attrs = parse_attrs(&inner[name_end..]);
    Some((
        Token::Open {
            name,
            attrs,
            self_closing,
        },
        end + 1,
    ))
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices().skip(1) {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return Some(i),
            None if c == '<' => return None,
            None => {}
        }
    }
    None
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < c.len() {
        while i < c.len() && c[i].is_whitespace() {
            i += 1;
        }
        let ks = i;
        while i < c.len() && !c[i].is_whitespace() && c[i] != '=' {
            i += 1;
        }
        let key: String = c[ks..i].iter().collect::<String>().to_ascii_lowercase();
        while i < c.len() && c[i].is_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < c.len() && c[i] == '=' {
            i += 1;
            while i < c.len() && c[i].is_whitespace() {
                i += 1;
            }
            if i < c.len() && (c[i] == '"' || c[i] == '\'') {
                let q = c[i];
                i += 1;
                let vs = i;
                while i < c.len() && c[i] != q {
                    i += 1;
                }
                val = c[vs..i].iter().collect();
                i += 1;
            } else {
                let vs = i;
                while i < c.len() && !c[i].is_whitespace() {
                    i += 1;
                }
                val = c[vs..i].iter().collect();
            }
        }
        if !key.is_empty() {
            out.push((key, htmlize::unescape_attribute(val).into_owned()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_readme_html() {
        let t = tokenize(
            r#"<p align="center"><img src="logo.png" width=200 alt='Logo'/></p><!-- c -->a &amp; b<br>"#,
        );
        assert_eq!(t.len(), 5);
        match &t[1] {
            Token::Open {
                name,
                attrs,
                self_closing,
            } => {
                assert_eq!(name, "img");
                assert!(self_closing);
                assert_eq!(Token::attr(attrs, "src"), Some("logo.png"));
                assert_eq!(Token::attr(attrs, "width"), Some("200"));
                assert_eq!(Token::attr(attrs, "alt"), Some("Logo"));
            }
            _ => panic!(),
        }
        assert_eq!(t[3], Token::Text("a & b".into()));
        assert!(matches!(&t[4], Token::Open { name, .. } if name == "br"));
        assert_eq!(tokenize("a < b").len(), 1);
    }

    #[test]
    fn decodes_all_entities() {
        let t = tokenize("&rarr; 2&times;3 &uuml; &euro; &#x2713; &#169; &unknown; AT&T");
        assert_eq!(t, [Token::Text("→ 2×3 ü € ✓ © &unknown; AT&T".into())]);
        // in attributes, `&name` without `;` before `=` stays (URL queries)
        let t = tokenize(r#"<a href="?a=1&copy=2&amp;b=&lt;" title="&quot;x&quot;">"#);
        let Token::Open { attrs, .. } = &t[0] else {
            panic!()
        };
        assert_eq!(Token::attr(attrs, "href"), Some("?a=1&copy=2&b=<"));
        assert_eq!(Token::attr(attrs, "title"), Some("\"x\""));
    }
}
