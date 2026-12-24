//! Access control over which origins may reach which IPC endpoints.
//!
//! The renderer installs `window.kurogane` in every V8 context (sub-frames
//! included). The router consults this table before a command is invoked or a
//! stream is opened and before an event subscription is accepted.
//!
//! - Policy is data. It maps a name to a rule for commands (commands and
//!   streams share a namespace) and separately for events. Unlisted names
//!   follow one default.
//! - By default an unlisted name is reachable only from the application's own
//!   origin (the origin of its start page). A page of any other origin (in a
//!   popup, an iframe or a window navigated away) reaches only what a rule
//!   names; the opaque origin reaches no unlisted name.
//! - Rules match [`Origin`] values (`scheme://host[:port]`); the opaque origin can
//!   never be listed.
//! - Commands owned by a native capability (the `fs.*` family) are
//!   authorized by that capability's grants and never by this table.
//!
//! The table is a "which origins are trusted" boundary. It does not defend
//! against compromised content inside a trusted origin (XSS).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use crate::error::ConfigError;

/// Security origin of a frame as `scheme://host[:port]` or opaque.
///
/// Serialized like `location.origin` with a lowercase scheme and host and
/// default ports elided. A `blob:` URL has the origin of the page that made it.
/// Frames without a host (`file:`, `data:` and `about:`) and unparseable URLs
/// are opaque. An opaque origin matches no rule and no grant.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin(Repr);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Repr {
    Tuple {
        scheme: String,
        host: String,
        port: Option<u16>,
    },
    Opaque,
}

impl Origin {
    /// Opaque origin.
    pub const OPAQUE: Origin = Origin(Repr::Opaque);

    /// Returns the origin of the document at `url` (browser side; never fails).
    pub fn from_url(url: &str) -> Origin {
        let document = match url::Url::parse(url) {
            // One level only, as in Chromium; a blob in a blob is opaque
            Ok(parsed) if parsed.scheme() == "blob" => url::Url::parse(parsed.path()),
            parsed => parsed,
        };
        document
            .ok()
            .and_then(|document| Origin::tuple(&document))
            .unwrap_or(Origin::OPAQUE)
    }

    /// Parses a configured origin such as `app://app` or
    /// `http://localhost:5173`.
    ///
    /// # Errors
    ///
    /// [`OriginError`] for a `text` that is not a URL, has no host, is a
    /// `blob:` or `file:` URL or carries a path, query, fragment or
    /// credentials.
    pub fn parse(text: &str) -> Result<Origin, OriginError> {
        let fail = |reason| OriginError {
            input: text.to_owned(),
            reason,
        };
        let parsed = url::Url::parse(text).map_err(|_| fail("not a URL"))?;
        if !matches!(parsed.path(), "" | "/") {
            return Err(fail("an origin has no path"));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(fail("an origin has no query or fragment"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(fail("an origin has no credentials"));
        }
        Origin::tuple(&parsed).ok_or_else(|| fail("the origin of the URL is opaque"))
    }

    fn tuple(parsed: &url::Url) -> Option<Origin> {
        if matches!(parsed.scheme(), "blob" | "file") {
            return None;
        }
        let host = parsed.host_str()?;
        Some(Origin(Repr::Tuple {
            scheme: parsed.scheme().to_ascii_lowercase(),
            host: host.to_ascii_lowercase(),
            port: parsed.port(),
        }))
    }

    /// Returns whether this is the opaque origin.
    pub fn is_opaque(&self) -> bool {
        self.0 == Repr::Opaque
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Tuple {
                scheme,
                host,
                port: Some(port),
            } => write!(f, "{scheme}://{host}:{port}"),
            Repr::Tuple {
                scheme,
                host,
                port: None,
            } => write!(f, "{scheme}://{host}"),
            Repr::Opaque => f.write_str("null"),
        }
    }
}

impl FromStr for Origin {
    type Err = OriginError;

    fn from_str(text: &str) -> Result<Origin, OriginError> {
        Origin::parse(text)
    }
}

/// Why a configured origin does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginError {
    input: String,
    reason: &'static str,
}

impl fmt::Display for OriginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid origin '{}': {}", self.input, self.reason)
    }
}

impl std::error::Error for OriginError {}

/// How one name may be reached.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AclRule {
    /// Only these origins; never the opaque origin.
    Allow(HashSet<Origin>),
    /// Any origin.
    AllowAll,
    /// A command owned by a native capability that authorizes every call
    /// itself. Commands only.
    Capability,
}

/// Behavior for names without a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultPolicy {
    /// Reachable from the application's own origin only.
    AppOrigin,
    /// Reachable from no origin.
    Deny,
}

/// Immutable permission table for commands, streams and events. It is built
/// before startup.
#[derive(Debug, Clone)]
pub(crate) struct CommandAcl {
    commands: HashMap<String, AclRule>,
    events: HashMap<String, AclRule>,
    default: DefaultPolicy,
    /// Origin of the application's start page. It is the only one an
    /// unlisted name admits by default. An opaque one admits nothing.
    app_origin: Origin,
}

impl CommandAcl {
    /// Empty table for the application whose start page has `app_origin`.
    pub(crate) fn new(app_origin: Origin) -> Self {
        Self {
            commands: HashMap::new(),
            events: HashMap::new(),
            default: DefaultPolicy::AppOrigin,
            app_origin,
        }
    }

    /// Origin of the application's start page.
    pub(crate) fn app_origin(&self) -> &Origin {
        &self.app_origin
    }

    /// Allows `origins` to invoke the command or open the stream `name`. The
    /// origins merge with an existing rule.
    ///
    /// # Errors
    ///
    /// [`ConfigError::OpaqueOrigin`] for an opaque origin.
    /// [`ConfigError::CapabilityCommand`] for a `name` that belongs to a
    /// native capability. The table is unchanged on error.
    pub(crate) fn allow(
        &mut self,
        name: impl Into<String>,
        origins: impl IntoIterator<Item = Origin>,
    ) -> Result<(), ConfigError> {
        allow_origins(&mut self.commands, name.into(), origins)
    }

    /// Makes the command or stream `name` reachable from any origin.
    ///
    /// # Errors
    ///
    /// [`ConfigError::CapabilityCommand`] for a `name` that belongs to a
    /// native capability.
    pub(crate) fn allow_all(&mut self, name: impl Into<String>) -> Result<(), ConfigError> {
        let name = name.into();
        if matches!(self.commands.get(&name), Some(AclRule::Capability)) {
            return Err(ConfigError::CapabilityCommand(name));
        }
        self.commands.insert(name, AclRule::AllowAll);
        Ok(())
    }

    /// Hands the command `name` to a native capability.
    ///
    /// # Errors
    ///
    /// [`ConfigError::CapabilityCommand`] for a `name` that already has a
    /// rule.
    pub(crate) fn capability(&mut self, name: &str) -> Result<(), ConfigError> {
        if self.commands.contains_key(name) {
            return Err(ConfigError::CapabilityCommand(name.to_owned()));
        }
        self.commands.insert(name.to_owned(), AclRule::Capability);
        Ok(())
    }

    /// Allows `origins` to subscribe to the event `name`. The origins merge
    /// with an existing rule.
    ///
    /// # Errors
    ///
    /// [`ConfigError::OpaqueOrigin`] for an opaque origin.
    pub(crate) fn allow_event(
        &mut self,
        name: impl Into<String>,
        origins: impl IntoIterator<Item = Origin>,
    ) -> Result<(), ConfigError> {
        allow_origins(&mut self.events, name.into(), origins)
    }

    /// Makes the event `name` subscribable from any origin.
    pub(crate) fn allow_event_all(&mut self, name: impl Into<String>) {
        self.events.insert(name.into(), AclRule::AllowAll);
    }

    /// Denies commands, streams and events without a rule.
    pub(crate) fn deny_unlisted(&mut self) {
        self.default = DefaultPolicy::Deny;
    }

    /// Returns whether `origin` may invoke the command or open the stream
    /// `name`. Capability-owned commands always pass here; their grants
    /// decide.
    pub(crate) fn allows(&self, name: &str, origin: &Origin) -> bool {
        self.decide(self.commands.get(name), origin)
    }

    /// Returns whether `origin` may subscribe to the event `name`.
    pub(crate) fn allows_event(&self, name: &str, origin: &Origin) -> bool {
        self.decide(self.events.get(name), origin)
    }

    fn decide(&self, rule: Option<&AclRule>, origin: &Origin) -> bool {
        match rule {
            Some(AclRule::Allow(origins)) => origins.contains(origin),
            Some(AclRule::AllowAll | AclRule::Capability) => true,
            // Two opaque origins compare equal and neither is this application
            None => match self.default {
                DefaultPolicy::AppOrigin => !origin.is_opaque() && *origin == self.app_origin,
                DefaultPolicy::Deny => false,
            },
        }
    }
}

/// Adds `origins` to the rule for `name` in `table`.
fn allow_origins(
    table: &mut HashMap<String, AclRule>,
    name: String,
    origins: impl IntoIterator<Item = Origin>,
) -> Result<(), ConfigError> {
    let origins: Vec<Origin> = origins.into_iter().collect();
    if origins.iter().any(Origin::is_opaque) {
        return Err(ConfigError::OpaqueOrigin(name));
    }
    match table.entry(name) {
        Entry::Vacant(slot) => {
            slot.insert(AclRule::Allow(origins.into_iter().collect()));
        }
        Entry::Occupied(mut slot) => match slot.get_mut() {
            AclRule::Allow(set) => set.extend(origins),
            AclRule::AllowAll => {}
            AclRule::Capability => return Err(ConfigError::CapabilityCommand(slot.key().clone())),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(text: &str) -> Origin {
        Origin::parse(text).unwrap()
    }

    #[test]
    fn origins_serialize_like_location_origin() {
        let cases = [
            ("app://app/index.html", "app://app"),
            ("APP://App/deep/page?x#y", "app://app"),
            (
                "http://localhost:5173/index.html?x=1",
                "http://localhost:5173",
            ),
            ("https://Example.com:443/a", "https://example.com"),
            ("http://localhost/", "http://localhost"),
        ];
        for (url, expected) in cases {
            assert_eq!(Origin::from_url(url).to_string(), expected, "{url}");
        }
    }

    #[test]
    fn a_blob_has_the_origin_of_the_page_that_made_it() {
        for (url, expected) in [
            ("blob:app://app/7f1c", "app://app"),
            ("blob:http://localhost:5173/7f1c", "http://localhost:5173"),
            ("blob:https://app@evil.example/7f1c", "https://evil.example"),
        ] {
            assert_eq!(Origin::from_url(url), origin(expected), "{url}");
        }
    }

    #[test]
    fn hostless_and_file_urls_are_opaque() {
        for url in [
            "blob:null/7f1c",
            "blob:file:///home/me/index.html",
            "blob:blob:app://app/7f1c",
            "blob:blob://app/7f1c",
            "file:///home/me/index.html",
            "data:text/html,hi",
            "about:blank",
            "not a url",
            "",
        ] {
            assert!(Origin::from_url(url).is_opaque(), "{url}");
        }
        assert_eq!(Origin::OPAQUE.to_string(), "null");
    }

    #[test]
    fn configured_origins_are_validated() {
        assert_eq!(
            origin("app://app/"),
            Origin::from_url("app://app/index.html")
        );
        for bad in [
            "app",
            "app://app/index.html",
            "app://app?x",
            "app://app#y",
            "file:///x",
            "blob://app",
            "https://u:p@x.example",
        ] {
            assert!(Origin::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_unlisted_name_admits_only_the_app_origin() {
        let app = origin("app://app");
        let acl = CommandAcl::new(app.clone());
        assert!(acl.allows("anything", &app));
        assert!(acl.allows_event("anything", &app));
        for other in [
            origin("https://evil.example"),
            origin("app://other"),
            origin("rt://app"),
            Origin::OPAQUE,
        ] {
            assert!(!acl.allows("anything", &other), "{other}");
            assert!(!acl.allows_event("anything", &other), "{other}");
        }
    }

    #[test]
    fn an_opaque_app_origin_admits_nothing() {
        let acl = CommandAcl::new(Origin::from_url("file:///frontend/index.html"));
        assert!(!acl.allows("anything", &Origin::OPAQUE));
        assert!(!acl.allows_event("anything", &Origin::OPAQUE));
    }

    #[test]
    fn allow_lists_origins_and_merges() {
        let mut acl = CommandAcl::new(origin("app://app"));
        acl.allow("cmd", [origin("app://app")]).unwrap();
        acl.allow("cmd", [origin("http://localhost:5173")]).unwrap();
        assert!(acl.allows("cmd", &origin("app://app")));
        assert!(acl.allows("cmd", &origin("http://localhost:5173")));
        assert!(!acl.allows("cmd", &origin("https://evil.example")));
        assert!(!acl.allows("cmd", &Origin::OPAQUE));

        assert!(acl.allows("other", &origin("app://app")), "unlisted");
        assert!(!acl.allows("other", &origin("https://evil.example")));
    }

    #[test]
    fn deny_unlisted_blocks_unknown_names() {
        let mut acl = CommandAcl::new(origin("app://app"));
        acl.allow_all("ping").unwrap();
        acl.allow("cmd", [origin("app://app")]).unwrap();
        acl.deny_unlisted();
        assert!(acl.allows("ping", &origin("https://anywhere.example")));
        assert!(acl.allows("cmd", &origin("app://app")));
        assert!(!acl.allows("secret", &origin("app://app")));
        assert!(
            !acl.allows_event("tick", &origin("app://app")),
            "unlisted events too"
        );
    }

    #[test]
    fn events_have_their_own_rules() {
        let app = origin("app://app");
        let evil = origin("https://evil.example");
        let mut acl = CommandAcl::new(app.clone());
        acl.allow_event("tick", [evil.clone()]).unwrap();
        assert!(acl.allows_event("tick", &evil));
        assert!(
            !acl.allows_event("tick", &app),
            "the rule replaces the default"
        );
        assert!(!acl.allows_event("other", &evil), "unlisted");
        assert!(
            acl.allows("tick", &app) && !acl.allows("tick", &evil),
            "an event rule is not a command rule"
        );

        acl.deny_unlisted();
        acl.allow_event_all("public");
        assert!(acl.allows_event("public", &evil));
        assert!(acl.allows_event("public", &Origin::OPAQUE));
        assert!(!acl.allows_event("other", &app));
        assert!(!acl.allows("tick", &app));
    }

    #[test]
    fn capability_commands_defer_to_grants() {
        let mut acl = CommandAcl::new(origin("app://app"));
        acl.capability("fs.read_file").unwrap();
        acl.deny_unlisted();
        assert!(
            acl.allows("fs.read_file", &origin("https://evil.example")),
            "the grant decides"
        );
        assert!(!acl.allows("fs.other", &origin("https://evil.example")));
    }

    #[test]
    fn acl_rules_and_capabilities_cannot_share_a_command() {
        let conflict = Err(ConfigError::CapabilityCommand("fs.read_file".to_owned()));

        let mut acl = CommandAcl::new(origin("app://app"));
        acl.capability("fs.read_file").unwrap();
        assert_eq!(acl.allow("fs.read_file", [origin("app://app")]), conflict);
        assert_eq!(acl.allow_all("fs.read_file"), conflict);

        let mut acl = CommandAcl::new(origin("app://app"));
        acl.allow_all("fs.read_file").unwrap();
        assert_eq!(acl.capability("fs.read_file"), conflict);
    }

    #[test]
    fn the_opaque_origin_cannot_be_permitted() {
        let mut acl = CommandAcl::new(origin("app://app"));
        assert_eq!(
            acl.allow("cmd", [origin("https://x.example"), Origin::OPAQUE]),
            Err(ConfigError::OpaqueOrigin("cmd".to_owned()))
        );
        assert_eq!(
            acl.allow_event("tick", [Origin::OPAQUE]),
            Err(ConfigError::OpaqueOrigin("tick".to_owned()))
        );
        assert!(
            acl.allows("cmd", &origin("app://app"))
                && !acl.allows("cmd", &origin("https://x.example")),
            "nothing was recorded: cmd is still unlisted"
        );
    }
}
