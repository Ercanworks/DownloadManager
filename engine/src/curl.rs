//! A browser's "Copy as cURL" command (bash or cmd form) turned into an address and the
//! headers the request needs (cookies, Referer, User-Agent, tokens).

/// True if the text looks like a cURL command at all.
pub fn is_curl(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("curl ") || t.starts_with("curl.exe ")
}

/// Headers that belong to one particular request or that the engine sets itself.
fn skipped(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with(':')
        || ["accept-encoding", "range", "if-range", "if-none-match", "if-modified-since", "content-length", "host", "connection"]
            .contains(&n.as_str())
}

/// Address and headers of a cURL command. Requests that send data are refused: only a plain
/// GET can be downloaded again.
pub fn parse(text: &str) -> Result<(String, Vec<(String, String)>), String> {
    let args = if text.contains("^\n") || text.contains("^\r\n") || text.contains("^\"") { split_cmd(text) } else { split_bash(text) };
    let mut it = args.into_iter();
    if !matches!(it.next().as_deref(), Some("curl" | "curl.exe")) {
        return Err("This is not a cURL command".into());
    }
    let mut url: Option<String> = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut add = |name: &str, value: &str| {
        let name = name.trim();
        if !name.is_empty() && !skipped(name) {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
            headers.push((name.to_string(), value.trim().to_string()));
        }
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-H" | "--header" => {
                if let Some((k, v)) = it.next().as_deref().and_then(|h| h.split_once(':')) {
                    add(k, v);
                }
            }
            // A value without "=" is a cookie file, which is not ours to read.
            "-b" | "--cookie" => {
                if let Some(c) = it.next().filter(|c| c.contains('=')) {
                    add("Cookie", &c);
                }
            }
            "-A" | "--user-agent" => add("User-Agent", &it.next().unwrap_or_default()),
            "-e" | "--referer" => add("Referer", &it.next().unwrap_or_default()),
            "--url" => url = it.next(),
            "-X" | "--request" => {
                let method = it.next().unwrap_or_default();
                if !method.eq_ignore_ascii_case("GET") {
                    return Err(format!("Only plain GET requests can be downloaded (this one is {method})"));
                }
            }
            "-d" | "--data" | "--data-raw" | "--data-binary" | "--data-urlencode" | "--data-ascii" | "-F" | "--form" | "--json" => {
                return Err("Only plain GET requests can be downloaded (this one sends data)".into());
            }
            // Options that take a value we do not need.
            "-o" | "--output" | "-u" | "--user" | "-x" | "--proxy" | "-m" | "--max-time" | "--connect-timeout" | "--retry" | "-w" | "--write-out" | "-r" | "--range" => {
                it.next();
            }
            a if url.is_none() && (a.starts_with("http://") || a.starts_with("https://")) => url = Some(a.to_string()),
            _ => {}
        }
    }
    let url = url.ok_or("The cURL command has no address")?;
    reqwest::Url::parse(&url).map_err(|_| format!("Invalid address: {url}"))?;
    Ok((url, headers))
}

/// bash quoting: '…', $'…', "…", backslash escapes and backslash-newline continuations.
fn split_bash(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                }
                Some('\n') | None => {}
                Some(n) => {
                    cur.push(n);
                    started = true;
                }
            },
            '\'' => {
                started = true;
                for n in chars.by_ref() {
                    if n == '\'' {
                        break;
                    }
                    cur.push(n);
                }
            }
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                started = true;
                while let Some(n) = chars.next() {
                    match n {
                        '\'' => break,
                        '\\' => match chars.next() {
                            Some('n') => cur.push('\n'),
                            Some('t') => cur.push('\t'),
                            Some('r') => cur.push('\r'),
                            Some(e) => cur.push(e),
                            None => {}
                        },
                        _ => cur.push(n),
                    }
                }
            }
            '"' => {
                started = true;
                while let Some(n) = chars.next() {
                    match n {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => cur.push(chars.next().unwrap_or_default()),
                        _ => cur.push(n),
                    }
                }
            }
            c if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(cur);
    }
    args
}

/// cmd form as Chrome writes it (`^"…^"`, `^&`, `^\^"`, `^` line ends): first cmd removes its
/// `^` escapes (not inside its own quotes), then the program splits its command line
/// (quotes group, `\"` is a quote character).
fn split_cmd(text: &str) -> Vec<String> {
    let mut line = String::new();
    let mut cmd_quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '^' if !cmd_quoted => match chars.next() {
                Some('\r') if chars.peek() == Some(&'\n') => {
                    chars.next();
                }
                Some('\n') | None => {}
                Some(n) => line.push(n),
            },
            '"' => {
                cmd_quoted = !cmd_quoted;
                line.push(c);
            }
            c => line.push(c),
        }
    }

    let mut args = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'"') => {
                chars.next();
                cur.push('"');
                started = true;
            }
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(cur);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(h: &'a [(String, String)], name: &str) -> Option<&'a str> {
        h.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    #[test]
    fn chrome_bash() {
        let cmd = "curl 'https://cdn.example.com/f/a%20b.zip?t=1' \\\n  -H 'accept: */*' \\\n  -H 'accept-encoding: gzip, br' \\\n  -b 'sid=abc; cf_clearance=x' \\\n  -H 'referer: https://example.com/' \\\n  -H $'sec-ch-ua: \"Chromium\";v=\\'142\\'' \\\n  -H 'user-agent: Mozilla/5.0 X'";
        let (url, h) = parse(cmd).unwrap();
        assert_eq!(url, "https://cdn.example.com/f/a%20b.zip?t=1");
        assert_eq!(header(&h, "cookie"), Some("sid=abc; cf_clearance=x"));
        assert_eq!(header(&h, "referer"), Some("https://example.com/"));
        assert_eq!(header(&h, "user-agent"), Some("Mozilla/5.0 X"));
        assert_eq!(header(&h, "sec-ch-ua"), Some("\"Chromium\";v='142'"));
        assert_eq!(header(&h, "accept-encoding"), None);
    }

    #[test]
    fn chrome_cmd() {
        let cmd = "curl ^\"https://cdn.example.com/f.zip?a=1^&b=2^\" ^\r\n  -H ^\"accept: */*^\" ^\r\n  -b ^\"sid=abc^\" ^\r\n  -H ^\"sec-ch-ua: ^\\^\"Chromium^\\^\";v=^\\^\"142^\\^\"^\" ^\r\n  -H ^\"user-agent: Mozilla/5.0 X^\"";
        let (url, h) = parse(cmd).unwrap();
        assert_eq!(url, "https://cdn.example.com/f.zip?a=1&b=2");
        assert_eq!(header(&h, "cookie"), Some("sid=abc"));
        assert_eq!(header(&h, "sec-ch-ua"), Some("\"Chromium\";v=\"142\""));
        assert_eq!(header(&h, "user-agent"), Some("Mozilla/5.0 X"));
    }

    #[test]
    fn refuses_requests_with_data() {
        assert!(parse("curl 'https://x.com/api' --data-raw '{\"a\":1}'").is_err());
        assert!(parse("curl -X POST https://x.com/api").is_err());
        assert!(parse("wget https://x.com/a.zip").is_err());
        assert!(is_curl("  curl https://x.com/a.zip"));
    }
}
