//! The single source of truth for the app origins trusted by native handlers and page scripts.
//! Host checks and origin checks are both exposed because navigation/subresource filters need a
//! hostname while WebView2 message sources need the full serialized origin (scheme and port).
use url::Url;

pub const PRIMARY: &str = "https://everglow-1c6db.web.app";
pub const ALTERNATE: &str = "https://everglow-1c6db.firebaseapp.com";
pub const HOME: &str = "https://everglow-1c6db.web.app/";

/// `HOME` parsed once (audit L-5): the `expect` here fires at first use,
/// pinned by the startup/origin tests, instead of panicking in a UI-thread
/// action handler if the const is ever edited into an invalid literal.
pub fn home_url() -> Url {
    static HOME_URL: std::sync::OnceLock<Url> = std::sync::OnceLock::new();
    HOME_URL
        .get_or_init(|| Url::parse(HOME).expect("HOME const must be a valid URL"))
        .clone()
}

pub const ORIGINS: [&str; 2] = [PRIMARY, ALTERNATE];
pub const HOSTS: [&str; 2] = ["everglow-1c6db.web.app", "everglow-1c6db.firebaseapp.com"];

/// Backend hosts needed for sign-in and data access. Requests to these are never ad-blocked;
/// keep this list in sync with the services the live site actually calls.
pub const ESSENTIAL_HOSTS: [&str; 5] = [
    "firestore.googleapis.com",
    "identitytoolkit.googleapis.com",
    "securetoken.googleapis.com",
    "us-central1-everglow-1c6db.cloudfunctions.net",
    "everglow-stream.khentplaysmoba.workers.dev",
];

/// Normalize a host for comparison: the `url` crate folds case but keeps a
/// trailing FQDN dot (`everglow-1c6db.web.app.` ≠ `everglow-1c6db.web.app`), so
/// every gate trims the dot and compares case-insensitively. All of
/// `allows_host`/`allows_origin`/`is_essential_host*` go through here so the
/// four origin gates can never disagree on a host spelling.
fn normalized_host(host: &str) -> &str {
    host.trim_end_matches('.')
}

fn host_matches(host: &str, known: &[&str]) -> bool {
    let host = normalized_host(host);
    known.iter().any(|known| known.eq_ignore_ascii_case(host))
}

pub fn allows_host(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host_matches(host, &HOSTS))
}

pub fn allows_origin(url: &Url) -> bool {
    // Compare scheme + normalized host + effective port against the trusted
    // origins instead of the serialized origin, which keeps a trailing dot
    // (`https://everglow-1c6db.web.app.`) and would reject a valid spelling.
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    // Parsed once (same OnceLock treatment HOME got in audit L-5): this runs
    // per WebView2 message on the trust-check path, and the expected origins
    // are compile-time constants. Parse failures drop the entry — the
    // startup/origin tests pin the consts so a bad edit fails loudly there.
    static TRUSTED_ORIGINS: std::sync::OnceLock<Vec<Url>> = std::sync::OnceLock::new();
    let origins = TRUSTED_ORIGINS.get_or_init(|| {
        ORIGINS
            .iter()
            .filter_map(|origin| Url::parse(origin).ok())
            .collect::<Vec<_>>()
    });
    origins.iter().any(|expected| {
        url.scheme() == expected.scheme()
            && expected.host_str().is_some_and(|expected_host| {
                normalized_host(host).eq_ignore_ascii_case(expected_host)
            })
            && expected.port_or_known_default() == Some(port)
    })
}

pub fn is_essential_host(url: &Url) -> bool {
    allows_host(url)
        || url
            .host_str()
            .is_some_and(|host| host_matches(host, &ESSENTIAL_HOSTS))
}

/// Host-string form of [`is_essential_host`] for the cheap request pre-filter:
/// case-insensitive exact match against HOSTS/ESSENTIAL_HOSTS, no parsing.
pub fn is_essential_host_str(host: &str) -> bool {
    host_matches(host, &HOSTS) || host_matches(host, &ESSENTIAL_HOSTS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_hosts_and_origins_only() {
        let home = Url::parse(HOME).unwrap();
        assert!(allows_host(&home));
        assert!(allows_origin(&home));
        assert!(allows_origin(&Url::parse(ALTERNATE).unwrap()));
        // HOSTS is spelled out separately from ORIGINS; keep the two in sync.
        let origin_hosts: Vec<String> = ORIGINS
            .iter()
            .filter_map(|origin| Url::parse(origin).ok())
            .filter_map(|url| url.host_str().map(str::to_owned))
            .collect();
        assert_eq!(HOSTS.len(), origin_hosts.len());
        assert!(HOSTS
            .iter()
            .zip(&origin_hosts)
            .all(|(host, origin_host)| *host == origin_host));

        assert!(!allows_host(
            &Url::parse("https://everglow-1c6db.web.app.evil.test/").unwrap()
        ));
        assert!(!allows_origin(
            &Url::parse("https://everglow-1c6db.web.app:444/").unwrap()
        ));
        assert!(!allows_origin(
            &Url::parse("http://everglow-1c6db.web.app/").unwrap()
        ));
    }

    #[test]
    fn essential_hosts_cover_the_backend_without_lookalikes() {
        for host in ESSENTIAL_HOSTS {
            assert!(is_essential_host(
                &Url::parse(&format!("https://{host}/")).unwrap()
            ));
        }
        for url in [
            "https://firestore.googleapis.com.evil.test/",
            "https://us-central1-everglow-1c6db.cloudfunctions.net.evil.test/",
            "https://everglow-stream.khentplaysmoba.workers.dev.evil.test/",
            "https://evil.test/",
        ] {
            assert!(!is_essential_host(&Url::parse(url).unwrap()), "{url}");
        }
    }

    #[test]
    fn trailing_dot_and_case_variants_match_the_same_gates() {
        // `url` keeps the trailing FQDN dot in `host_str`/origin, so the
        // gates must normalize it (audit M-1) or the same host spelled two
        // ways would be trusted by one gate and rejected by another.
        for dotted in [
            "https://everglow-1c6db.web.app./",
            "https://EVERGLOW-1C6DB.WEB.APP./",
            "https://firestore.googleapis.com./",
        ] {
            let url = Url::parse(dotted).unwrap();
            assert!(is_essential_host(&url), "{dotted}");
            assert!(is_essential_host_str(url.host_str().unwrap()), "{dotted}");
        }
        let dotted_home = Url::parse("https://everglow-1c6db.web.app./").unwrap();
        assert!(allows_host(&dotted_home));
        assert!(allows_origin(&dotted_home));
        assert!(is_essential_host_str("everglow-1c6db.web.app."));
        // Normalizing must not widen trust: lookalikes and other ports/schemes
        // with a trailing dot still fail every gate.
        assert!(!allows_host(
            &Url::parse("https://everglow-1c6db.web.app.evil.test./").unwrap()
        ));
        assert!(!allows_origin(
            &Url::parse("https://everglow-1c6db.web.app.:444/").unwrap()
        ));
        assert!(!allows_origin(
            &Url::parse("http://everglow-1c6db.web.app./").unwrap()
        ));
        assert!(!is_essential_host_str(
            "firestore.googleapis.com.evil.test."
        ));
    }

    #[test]
    fn essential_host_str_matches_case_insensitively_and_exactly() {
        for host in ESSENTIAL_HOSTS {
            assert!(is_essential_host_str(host), "{host}");
            assert!(
                is_essential_host_str(&host.to_ascii_uppercase()),
                "case-insensitive: {host}"
            );
        }
        assert!(is_essential_host_str("everglow-1c6db.web.app"));
        assert!(!is_essential_host_str("firestore.googleapis.com.evil.test"));
        assert!(!is_essential_host_str("evil.test"));
        assert!(!is_essential_host_str(""));
    }
}
