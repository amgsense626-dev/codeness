use std::net::IpAddr;

fn cidr_contains(pattern: &str, target: IpAddr) -> bool {
    let Some((network, prefix)) = pattern.split_once('/') else {
        return false;
    };
    let Ok(network) = network
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    let (target, network, maximum) = match (target, network) {
        (IpAddr::V4(target), IpAddr::V4(network)) => {
            (target.octets().to_vec(), network.octets().to_vec(), 32)
        }
        (IpAddr::V6(target), IpAddr::V6(network)) => {
            (target.octets().to_vec(), network.octets().to_vec(), 128)
        }
        _ => return false,
    };
    if prefix > maximum {
        return false;
    }
    let whole_bytes = usize::from(prefix / 8);
    let remaining_bits = prefix % 8;
    target[..whole_bytes] == network[..whole_bytes]
        && (remaining_bits == 0 || {
            let mask = u8::MAX << (8 - remaining_bits);
            target[whole_bytes] & mask == network[whole_bytes] & mask
        })
}

fn host_and_port(pattern: &str) -> Option<(&str, u16)> {
    if let Some(bracketed) = pattern.strip_prefix('[') {
        let (host, port) = bracketed.split_once("]:")?;
        return port.parse().ok().map(|port| (host, port));
    }
    if pattern.matches(':').count() == 1 {
        let (host, port) = pattern.split_once(':')?;
        if !host.is_empty() {
            return port.parse().ok().map(|port| (host, port));
        }
    }
    None
}

fn host_matches(pattern: &str, hostname: &str, target_ip: Option<IpAddr>) -> bool {
    let pattern = pattern.trim_start_matches('[').trim_end_matches(']');
    match (pattern.parse::<IpAddr>(), target_ip) {
        (Ok(pattern), Some(target)) => pattern == target,
        _ => hostname == pattern,
    }
}

/// Match one URL against the comma/whitespace-separated NO_PROXY forms used by
/// the provider and upstream-proxy environment.
pub(crate) fn should_bypass_proxy(url_string: &str, no_proxy: Option<&str>) -> bool {
    let Some(no_proxy) = no_proxy else {
        return false;
    };
    if no_proxy == "*" {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(url_string) else {
        return false;
    };
    let hostname = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let target_ip = hostname
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok();
    let target_port = url
        .port()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    no_proxy
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| {
            let pattern = pattern.trim().to_ascii_lowercase();
            if pattern.contains('/') {
                return target_ip.is_some_and(|target| cidr_contains(&pattern, target));
            }
            if let Some((host, port)) = host_and_port(&pattern) {
                return port == target_port && host_matches(host, &hostname, target_ip);
            }
            if let Some(suffix) = pattern.strip_prefix("*.") {
                return !suffix.is_empty() && hostname.ends_with(&format!(".{suffix}"));
            }
            if let Some(suffix) = pattern.strip_prefix('.') {
                return hostname == suffix || hostname.ends_with(&pattern);
            }
            host_matches(&pattern, &hostname, target_ip)
        })
}

pub(crate) fn proxy_url_for_target(
    proxy_url: &reqwest::Url,
    target: &reqwest::Url,
    no_proxy: Option<&str>,
) -> Option<reqwest::Url> {
    (!should_bypass_proxy(target.as_str(), no_proxy)).then(|| proxy_url.clone())
}
