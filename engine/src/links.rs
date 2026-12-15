//! Download lists in text files: one address per line, or IDM's export format (.ef2),
//! which keeps the headers a download needs:
//!
//! ```text
//! <
//! https://example.com/file.zip
//! referer: https://example.com/
//! User-Agent: Mozilla/5.0 ...
//! >
//! ```

/// One address with its headers.
pub type Link = (String, Vec<(String, String)>);

/// Headers that are worth keeping in an export.
const KEPT: [&str; 3] = ["referer", "user-agent", "cookie"];

/// Reads either format: IDM blocks, else every http(s) address in the text.
pub fn parse(text: &str) -> Vec<Link> {
    let mut out = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.lines().map(str::trim) {
        match (line, block.as_mut()) {
            ("<", _) => block = Some(Vec::new()),
            (">", Some(lines)) => {
                let mut lines = lines.iter();
                if let Some(url) = lines.next().filter(|u| is_http(u)) {
                    let headers = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                        .filter(|(k, v)| !v.is_empty() && KEPT.contains(&k.to_ascii_lowercase().as_str()))
                        .collect();
                    out.push((url.to_string(), headers));
                }
                block = None;
            }
            (_, Some(lines)) if !line.is_empty() => lines.push(line),
            _ => {}
        }
    }
    if out.is_empty() {
        out = text.split_whitespace().filter(|w| is_http(w)).map(|u| (u.to_string(), Vec::new())).collect();
    }
    out
}

/// IDM's export format (.ef2), with CRLF line ends like IDM writes them.
pub fn to_ef2(links: &[Link]) -> String {
    let mut s = String::new();
    for (url, headers) in links {
        s.push_str("<\r\n");
        s.push_str(url);
        s.push_str("\r\n");
        for (k, v) in headers.iter().filter(|(k, _)| KEPT.contains(&k.to_ascii_lowercase().as_str())) {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        s.push_str(">\r\n");
    }
    s
}

fn is_http(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ef2_round_trip() {
        let links = vec![
            ("https://a.com/x.zip".to_string(), vec![("Referer".into(), "https://a.com/".into()), ("Accept".into(), "*/*".into())]),
            ("https://b.com/y.iso".to_string(), vec![]),
        ];
        let parsed = parse(&to_ef2(&links));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].1, vec![("Referer".to_string(), "https://a.com/".to_string())]);
        assert_eq!(parsed[1], ("https://b.com/y.iso".to_string(), vec![]));
    }

    #[test]
    fn plain_text() {
        let parsed = parse("https://a.com/1.zip\n  http://b.com/2.zip junk\nftp://c.com/3");
        assert_eq!(parsed.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(), ["https://a.com/1.zip", "http://b.com/2.zip"]);
    }
}
