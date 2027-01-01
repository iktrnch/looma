use super::*;
use reqwest::Url;
use std::{net::IpAddr, time::Duration};

#[derive(serde::Deserialize)]
pub(super) struct Endpoint {
    base: String,
}

fn public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !ip.is_multicast()
                && !matches!(
                    ip.octets(),
                    [0 | 240..=255, ..]
                        | [100, 64..=127, ..]
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                        | [198, 18..=19, ..]
                )
        }
        IpAddr::V6(ip) => {
            matches!(ip.segments()[0], 0x2000..=0x3fff)
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

fn origin(raw: &str) -> Result<Url, &'static str> {
    let message = "Enter an HTTPS origin with no path, credentials, query or fragment.";
    let raw = raw.trim();
    let url = Url::parse(raw).map_err(|_| message)?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains(['@', '\\'])
        || raw.chars().any(char::is_whitespace)
        || !raw
            .split_once("://")
            .is_some_and(|(_, v)| !v.strip_suffix('/').unwrap_or(v).contains('/'))
    {
        return Err(message);
    }
    if url.port() == Some(5662) {
        return Err("Port 5662 is private. Use the public HTTPS proxy address.");
    }
    if let Some(domain) = url.domain() {
        let name = domain.trim_end_matches('.');
        if !name.contains('.')
            || name.ends_with(".localhost")
            || name.ends_with(".local")
            || name.ends_with(".internal")
            || name.ends_with(".home.arpa")
            || name.split('.').any(|s| {
                s.is_empty()
                    || s.len() > 63
                    || s.starts_with('-')
                    || s.ends_with('-')
                    || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err("Use a public DNS name for the webhook host.");
        }
    }
    Ok(url)
}

fn urls(base: &str) -> Value {
    json!({"base":base,"linear":format!("{base}/webhooks/linear"),"github":format!("{base}/webhooks/github"),"manifest":linear::manifest(base)})
}

pub(super) async fn save(
    State(setup): State<Installation>,
    Json(input): Json<Endpoint>,
) -> ApiResult {
    let url = origin(&input.base).map_err(invalid)?;
    let host = url
        .host_str()
        .ok_or_else(|| invalid("Enter a public hostname."))?
        .trim_matches(['[', ']']);
    let lookup = tokio::net::lookup_host((host, url.port_or_known_default().unwrap_or(443)));
    let dns_error = || invalid("Cannot resolve the hostname. Publish its DNS record and retry.");
    let mut addresses = tokio::time::timeout(Duration::from_secs(5), lookup)
        .await
        .map_err(|_| dns_error())?
        .map_err(|_| dns_error())?
        .peekable();
    if addresses.peek().is_none() {
        return Err(dns_error());
    }
    if !addresses.all(|addr| public(addr.ip())) {
        return Err(invalid(
            "The webhook host resolves to a private or reserved address. Use the public proxy hostname.",
        ));
    }
    let base = url.origin().ascii_serialization();
    setup
        .write("webhook-origin", base.as_bytes())
        .map_err(|_| storage_error())?;
    Ok(Json(urls(&base)))
}

pub(super) async fn status(State(setup): State<Installation>) -> ApiResult {
    let path = setup.directory.join("webhook-origin");
    let endpoint = if present(&path).map_err(|_| storage_error())? {
        let base = fs::read_to_string(path).map_err(|_| storage_error())?;
        urls(
            &origin(&base)
                .map_err(invalid)?
                .origin()
                .ascii_serialization(),
        )
    } else {
        Value::Null
    };
    let linear = setup
        .read::<linear::Connection>("linear.json")
        .map_err(|_| storage_error())?
        .filter(|app| endpoint["base"] == app.base);
    let github = setup
        .read::<github::Connection>("github.json")
        .map_err(|_| storage_error())?
        .filter(|app| endpoint["base"] == app.base);
    Ok(Json(
        json!({"mappings":setup.read::<Vec<mappings::Mapping>>("mappings.json").map_err(|_|storage_error())?.unwrap_or_default(),"github":github.map(|app|app.summary()),"mode":"setup","endpoint":endpoint,"teams":linear.map(|app|app.teams)}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_origins_produce_webhook_paths() {
        for input in [
            "http://hooks.example.com",
            "https://user@hooks.example.com",
            "https://localhost",
            "https://server.local",
            "https://hooks.example.com:5662",
            "https://hooks.example.com/a/..",
            "https://hooks.example.com/?key=hidden",
            "https://hooks.example.com/#secret",
        ] {
            assert!(origin(input).is_err());
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "100.64.0.1",
            "192.168.0.5",
            "169.254.169.254",
            "::1",
            "::ffff:10.1.2.3",
            "fd00::1",
            "fe80::1",
            "2001:db8::1",
        ] {
            assert!(!public(ip.parse().unwrap()));
        }
        let base = origin("https://Hooks.Example.com:443/")
            .unwrap()
            .origin()
            .ascii_serialization();
        assert_eq!(
            urls(&base)["linear"],
            "https://hooks.example.com/webhooks/linear"
        );
        assert_eq!(
            urls(&base)["github"],
            "https://hooks.example.com/webhooks/github"
        );
    }
}
