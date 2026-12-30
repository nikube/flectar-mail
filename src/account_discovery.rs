//! The servers a new mail account's form fills in from its email address
//! (#478): the person's other accounts on the same domain, Gmail's servers
//! for a Gmail address, and otherwise what
//! `flectar_mail_core::accounts::autoconfig` finds for the domain. Only a
//! form whose servers are still untouched, or still show the last
//! suggestion, is filled in.
//!
//! The domain's JMAP server is looked up beside the mail servers, which
//! never wait for it. The form shows the host that takes the password before
//! it can connect. IMAP stays chosen, with an offer to change to JMAP, unless
//! the domain has no other incoming server.

use super::*;
use flectar_mail_core::accounts::autoconfig::{self, DavSource, Discovery, JmapDiscovery, Source};
use flectar_mail_core::models::{
    AccountSettings, AuthKind, ConnectionSecurity, MailConnectionSettings,
};
use std::sync::atomic::{AtomicU64, Ordering};

/// How long an address has to stay unchanged before it's looked up, so
/// typing it doesn't start a lookup per character.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(600);

/// Counts the form's suggestions, so the check of a server that is no longer
/// asked about is dropped.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Counts the lookups, likewise. One goes on while the form asks about the
/// same domain.
static LOOKUP: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Form {
    /// The servers last filled in, which the next suggestion may replace.
    servers: Option<AccountConfig>,
    /// The username last filled in, likewise.
    username: Option<String>,
    /// The JMAP address last filled in, likewise.
    jmap_url: Option<String>,
    /// What was found for the last domain looked up.
    found: Option<Found>,
    /// The lookup changed the form from IMAP to the protocol of the only
    /// server it found.
    switched: bool,
}

/// What the lookups found for a domain. The outer `None` stands for a
/// lookup that is still running.
#[derive(Clone, Default)]
struct Found {
    domain: String,
    /// The address the lookup began with.
    address: String,
    servers: Option<Option<Discovery>>,
    jmap: Option<Option<JmapDiscovery>>,
}

impl Found {
    fn running(&self) -> bool {
        self.servers.is_none() || self.jmap.is_none()
    }

    /// Whether a form with `protocol` needs no new lookup. One that found
    /// nothing for it runs again.
    fn answers(&self, protocol: MailProtocol) -> bool {
        self.running()
            || if protocol == MailProtocol::Jmap {
                matches!(self.jmap, Some(Some(_)))
            } else {
                matches!(self.servers, Some(Some(_)))
            }
    }

    /// Whether what was found so far is right for `email` too.
    fn fits(&self, email: &str) -> bool {
        self.address == email.trim()
            || !matches!(&self.servers, Some(Some(servers)) if servers.personal())
    }
}

thread_local! {
    static FORM: RefCell<Form> = RefCell::default();
}

pub(super) fn install(app: &AppWindow, runtime: &tokio::runtime::Handle) {
    let discovery = app.global::<AccountDiscovery>();
    let window = app.as_weak();
    discovery.on_use_gmail_servers(move || {
        if let Some(app) = window.upgrade() {
            use_gmail_servers(&app);
        }
    });
    discovery.on_stop(stop);
    let window = app.as_weak();
    let runtime = runtime.clone();
    discovery.on_check_server(move || {
        if let Some(app) = window.upgrade() {
            check_server(&app, &runtime);
        }
    });
}

/// A form opens anew or edits an account, whose own address is no suggestion.
fn stop() {
    drop_lookup();
    FORM.with_borrow_mut(|form| form.jmap_url = None);
}

/// Drops the lookup or check that still runs.
fn drop_lookup() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    LOOKUP.fetch_add(1, Ordering::SeqCst);
    FORM.with_borrow_mut(|form| form.found.take_if(|found| found.running()));
}

/// A pending lookup from the manual form must never redirect an app password.
/// The Gmail shortcut uses Google's servers even on a custom Workspace domain.
pub(super) fn use_gmail_servers(app: &AppWindow) {
    drop_lookup();
    fill(app, &gmail_imap_config(""), None);
}

/// Fills in the form's servers for `email`, or starts looking them up.
pub(super) fn suggest(
    app: &AppWindow,
    configs: &[AccountConfig],
    email: &str,
    runtime: &tokio::runtime::Handle,
) {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    let notice = app.global::<AccountDiscovery>();
    notice.set_confirmed(false);
    notice.set_offers_jmap(false);
    switch_back(app, email);
    let Some(protocol) = form_protocol(app) else {
        drop_lookup();
        notice.set_state("".into());
        return;
    };
    if !takes_suggestion(app, protocol) {
        // The person entered servers of their own.
        drop_lookup();
        FORM.with_borrow_mut(|form| {
            *form = Form {
                found: form.found.take(),
                ..Form::default()
            }
        });
        notice.set_state("".into());
        return;
    }
    if protocol != MailProtocol::Jmap
        && let Some(config) = suggested_mail_transport(configs, email, protocol)
    {
        drop_lookup();
        fill(app, &config, None);
        notice.set_state("".into());
        return;
    }
    let Some(domain) = lookup_domain(email) else {
        drop_lookup();
        clear(app);
        notice.set_state("".into());
        return;
    };
    let kept = FORM.with_borrow(|form| {
        form.found
            .clone()
            .filter(|found| found.domain == domain && found.answers(protocol) && found.fits(email))
    });
    match kept {
        Some(found) => apply(app, email, &found),
        None => look_up(app, email, domain, runtime),
    }
}

/// Starts looking up the servers for `email`, an address at `domain`.
fn look_up(app: &AppWindow, email: &str, domain: String, runtime: &tokio::runtime::Handle) {
    let lookup = LOOKUP.fetch_add(1, Ordering::SeqCst) + 1;
    // The servers of another address don't stay while this one is looked up.
    clear(app);
    let notice = app.global::<AccountDiscovery>();
    notice.set_domain(domain.as_str().into());
    FORM.with_borrow_mut(|form| {
        form.found = Some(Found {
            domain,
            address: email.trim().to_owned(),
            ..Found::default()
        });
    });
    notice.set_state("looking".into());
    let window = app.as_weak();
    let address = email.trim().to_owned();
    let again = runtime.clone();
    runtime.spawn(async move {
        tokio::time::sleep(SETTLE).await;
        if LOOKUP.load(Ordering::SeqCst) != lookup {
            return;
        }
        let arrived = |put: Box<dyn FnOnce(&mut Found) + Send>| {
            let again = again.clone();
            let _ = window.upgrade_in_event_loop(move |app| {
                if LOOKUP.load(Ordering::SeqCst) != lookup {
                    return;
                }
                let email = app.get_account_email();
                if let Some(domain) = arrive(&app, &email, put) {
                    look_up(&app, &email, domain, &again);
                }
            });
        };
        autoconfig::discover_account(
            &address,
            |servers| {
                let servers = servers.cloned();
                arrived(Box::new(move |found| found.servers = Some(servers)));
            },
            |jmap| arrived(Box::new(move |found| found.jmap = Some(jmap))),
        )
        .await;
    });
}

/// Changes the form to the protocol of the only server found.
fn switch(app: &AppWindow, protocol: MailProtocol) {
    app.set_account_protocol(protocol.as_str().into());
    FORM.with_borrow_mut(|form| form.switched = true);
}

/// Returns to IMAP for an address of another domain, when the lookup for the
/// one before changed the protocol by itself.
fn switch_back(app: &AppWindow, email: &str) {
    let domain = lookup_domain(email);
    let other_domain = FORM.with_borrow(|form| {
        let found = form.found.as_ref().map(|found| found.domain.as_str());
        form.switched && found != domain.as_deref()
    });
    if !other_domain {
        return;
    }
    FORM.with_borrow_mut(|form| form.switched = false);
    let Some(protocol) = form_protocol(app) else {
        return;
    };
    if app.global::<AccountDiscovery>().get_protocol_chosen() || !takes_suggestion(app, protocol) {
        return;
    }
    clear(app);
    app.set_account_protocol("imap".into());
    app.set_incoming_port(standard_incoming_port(MailProtocol::Imap).into());
}

/// Keeps a result of the lookup, and shows it if the form still waits for
/// one. What it shows already stays as it is, apart from the offer of JMAP.
/// Gives the domain to look up again when the result is only right for the
/// address the lookup began with, and `email` is another one.
fn arrive(app: &AppWindow, email: &str, put: impl FnOnce(&mut Found)) -> Option<String> {
    let found = FORM.with_borrow_mut(|form| {
        let found = form.found.as_mut()?;
        put(found);
        Some(found.clone())
    })?;
    if !found.fits(email) {
        return Some(found.domain);
    }
    match app.global::<AccountDiscovery>().get_state().as_str() {
        "looking" => apply(app, email, &found),
        "found" => offer_jmap(app, &found),
        _ => {}
    }
    None
}

/// Offers JMAP in a form filled in with other servers, until the person has
/// chosen a protocol or entered servers of their own.
fn offer_jmap(app: &AppWindow, found: &Found) {
    let notice = app.global::<AccountDiscovery>();
    let offers = !notice.get_protocol_chosen()
        && matches!(found.jmap, Some(Some(_)))
        && form_protocol(app).is_some_and(|protocol| {
            protocol != MailProtocol::Jmap && takes_suggestion(app, protocol)
        });
    notice.set_offers_jmap(offers);
}

/// The form's protocol, when its servers can be suggested.
fn form_protocol(app: &AppWindow) -> Option<MailProtocol> {
    match MailProtocol::parse(app.get_account_protocol().as_str()) {
        Some(protocol @ (MailProtocol::Imap | MailProtocol::Pop3 | MailProtocol::Jmap)) => {
            Some(protocol)
        }
        _ => None,
    }
}

fn standard_incoming_port(protocol: MailProtocol) -> &'static str {
    if protocol == MailProtocol::Pop3 {
        "995"
    } else {
        "993"
    }
}

/// Whether the JMAP address `url` is the last suggestion, not one the person
/// typed.
pub(super) fn filled_in(url: &str) -> bool {
    FORM.with_borrow(|form| form.jmap_url.as_deref() == Some(url))
}

/// Whether the form's servers are still untouched or show the last
/// suggestion, so a new suggestion may replace them.
fn takes_suggestion(app: &AppWindow, protocol: MailProtocol) -> bool {
    if protocol == MailProtocol::Jmap {
        let url = app.get_jmap_url();
        return url.trim().is_empty() || filled_in(&url);
    }
    let shows_last = FORM.with_borrow(|form| {
        form.servers.as_ref().is_some_and(|config| {
            // Another protocol's button changes a standard port with it.
            let port = app.get_incoming_port();
            let filled = config.incoming_port.to_string();
            let same_port = port == filled
                || (port == standard_incoming_port(protocol)
                    && filled == standard_incoming_port(config.mail_protocol));
            app.get_incoming_host().as_str() == config.incoming_host
                && same_port
                && app.get_smtp_host().as_str() == config.smtp_host
                && app.get_smtp_port().as_str() == config.smtp_port.to_string()
                && app.get_incoming_security().as_str()
                    == config.settings.connection.incoming_security.as_str()
                && app.get_smtp_security().as_str()
                    == config.settings.connection.smtp_security.as_str()
                && app.get_trusted_certificate_pem().as_str()
                    == config.settings.connection.trusted_certificate_pem
        })
    });
    shows_last
        || (app.get_incoming_host().trim().is_empty()
            && app.get_smtp_host().trim().is_empty()
            && [
                standard_incoming_port(MailProtocol::Imap),
                standard_incoming_port(MailProtocol::Pop3),
            ]
            .contains(&app.get_incoming_port().as_str())
            && app.get_smtp_port().as_str() == "465"
            && app.get_incoming_security().as_str() == "tls"
            && app.get_smtp_security().as_str() == "tls"
            && app.get_trusted_certificate_pem().trim().is_empty())
}

/// The address's domain to look up: lowercase, with at least one dot.
fn lookup_domain(email: &str) -> Option<String> {
    let domain = mail_domain(email)?.to_lowercase();
    domain.contains('.').then_some(domain)
}

/// Shows what was found and fills the form in with it.
fn apply(app: &AppWindow, email: &str, found: &Found) {
    let notice = app.global::<AccountDiscovery>();
    notice.set_domain(found.domain.as_str().into());
    let Some(protocol) = form_protocol(app) else {
        notice.set_state("".into());
        return;
    };
    if !takes_suggestion(app, protocol) {
        notice.set_state("".into());
        return;
    }
    if protocol == MailProtocol::Jmap {
        match &found.jmap {
            Some(Some(jmap)) => fill_jmap(app, email, jmap),
            Some(None) => {
                notice.set_jmap(true);
                notice.set_state("none".into());
            }
            None => notice.set_state("looking".into()),
        }
        return;
    }
    let Some(servers) = &found.servers else {
        notice.set_state("looking".into());
        return;
    };
    notice.set_jmap(false);
    let chosen = notice.get_protocol_chosen();
    let filled = servers.as_ref().filter(|discovery| {
        // A provider with only POP3 gets a POP3 form, unless the person
        // chose the protocol.
        let protocol = if discovery.incoming(protocol).is_none()
            && protocol == MailProtocol::Imap
            && discovery.pop3.is_some()
            && !chosen
        {
            switch(app, MailProtocol::Pop3);
            MailProtocol::Pop3
        } else {
            protocol
        };
        transport(email, protocol, discovery).is_some_and(|(config, username)| {
            fill(app, &config, username.as_deref());
            true
        })
    });
    let Some(discovery) = filled else {
        // Another protocol's servers don't stay.
        clear(app);
        // Likewise one with only JMAP, once that lookup is through.
        match &found.jmap {
            None if !chosen => notice.set_state("looking".into()),
            Some(Some(jmap)) if !chosen && protocol == MailProtocol::Imap => {
                switch(app, MailProtocol::Jmap);
                fill_jmap(app, email, jmap);
            }
            _ => notice.set_state("none".into()),
        }
        return;
    };
    notice.set_source(source_name(DavSource::Config(discovery.source)).into());
    notice.set_mail_host(discovery.mail_host.as_deref().unwrap_or_default().into());
    notice.set_trusted(discovery.trusted);
    notice.set_checked(true);
    notice.set_confirmed(false);
    notice.set_state("found".into());
    offer_jmap(app, found);
}

/// Fills in the JMAP server found, and says where it came from.
fn fill_jmap(app: &AppWindow, email: &str, jmap: &JmapDiscovery) {
    app.set_jmap_url(jmap.url.as_str().into());
    FORM.with_borrow_mut(|form| form.jmap_url = Some(jmap.url.clone()));
    let username = jmap.username.as_ref().map(|name| name.for_address(email));
    fill_username(app, email, username.as_deref());
    let notice = app.global::<AccountDiscovery>();
    notice.set_jmap(true);
    notice.set_source(source_name(jmap.source).into());
    notice.set_mail_host(jmap.host.as_str().into());
    notice.set_trusted(jmap.trusted);
    notice.set_checked(jmap.checked);
    notice.set_confirmed(false);
    notice.set_state("found".into());
}

/// `AccountDiscovery.source`'s name for where settings came from.
fn source_name(source: DavSource) -> &'static str {
    match source {
        DavSource::Config(Source::Provider) => "provider",
        DavSource::Config(Source::Database) => "database",
        DavSource::Config(Source::MailHost) => "mail-host",
        DavSource::Dns => "dns",
        DavSource::WellKnown => "website",
    }
}

/// Asks the JMAP server the person just confirmed whether it is one, which
/// also tells the host that takes the password. Until then the form can't
/// connect.
fn check_server(app: &AppWindow, runtime: &tokio::runtime::Handle) {
    let shown = app.get_jmap_url();
    let found = FORM.with_borrow(|form| form.found.as_ref()?.jmap.clone()?);
    let notice = app.global::<AccountDiscovery>();
    let Some(found) = found.filter(|found| found.url == shown.as_str()) else {
        // The person typed another address, which is theirs.
        notice.set_state("".into());
        return;
    };
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    notice.set_state("checking".into());
    let window = app.as_weak();
    runtime.spawn(async move {
        let checked = autoconfig::check_jmap(&found).await;
        let _ = window.upgrade_in_event_loop(move |app| {
            if GENERATION.load(Ordering::SeqCst) == generation {
                apply_check(&app, &found, checked);
            }
        });
    });
}

/// Shows what the confirmed server answered. One of another domain, which a
/// redirect led to, has to be confirmed as well.
fn apply_check(app: &AppWindow, confirmed: &JmapDiscovery, checked: Option<JmapDiscovery>) {
    let same = checked
        .as_ref()
        .is_some_and(|checked| autoconfig::same_server_domain(&confirmed.url, &checked.url));
    let found = FORM.with_borrow_mut(|form| {
        let found = form.found.as_mut()?;
        found.jmap = Some(checked);
        Some(found.clone())
    });
    let Some(found) = found else {
        return;
    };
    if found.jmap == Some(None) {
        clear(app);
    }
    apply(app, app.get_account_email().as_str(), &found);
    let notice = app.global::<AccountDiscovery>();
    if notice.get_state() == "found" {
        notice.set_confirmed(same);
    }
}

/// Shows the server of another domain to which the domain's own address, or
/// the one filled in, led while connecting, for the person to confirm. Nobody
/// has signed in there. A form that asks about another domain by now, or in
/// which the person typed a server, stays as it is.
pub(super) fn led_elsewhere(app: &AppWindow, jmap: JmapDiscovery) {
    let email = app.get_account_email();
    let Some(domain) = lookup_domain(&email) else {
        return;
    };
    if form_protocol(app) != Some(MailProtocol::Jmap)
        || !takes_suggestion(app, MailProtocol::Jmap)
        || !jmap.is_for(&email)
    {
        return;
    }
    // A lookup that still runs has nothing to add.
    drop_lookup();
    let found = FORM.with_borrow_mut(|form| {
        let known = form.found.take().filter(|found| found.domain == domain);
        let found = Found {
            domain,
            address: email.trim().to_owned(),
            servers: Some(known.and_then(|found| found.servers.flatten())),
            jmap: Some(Some(jmap)),
        };
        form.found = Some(found.clone());
        found
    });
    apply(app, &email, &found);
}

/// The form's servers for `protocol` from what was found, with the sign-in
/// name the file gives.
fn transport(
    email: &str,
    protocol: MailProtocol,
    discovery: &Discovery,
) -> Option<(AccountConfig, Option<String>)> {
    let incoming = discovery.incoming(protocol)?;
    let smtp = discovery.smtp.as_ref();
    let config = AccountConfig {
        id: 0,
        email: email.trim().into(),
        display_name: None,
        name: None,
        avatar_url: None,
        provider: Provider::Generic,
        auth_kind: AuthKind::Password,
        mail_protocol: protocol,
        username: String::new(),
        jmap_url: String::new(),
        jmap_account_id: None,
        ews_url: String::new(),
        incoming_host: incoming.host.clone(),
        incoming_port: incoming.port,
        smtp_host: smtp.map(|server| server.host.clone()).unwrap_or_default(),
        smtp_port: smtp.map_or(465, |server| server.port),
        settings: AccountSettings::new(MailConnectionSettings::new(
            incoming.security,
            smtp.map_or(ConnectionSecurity::Tls, |server| server.security),
        )),
    };
    let username = incoming.username.as_ref();
    Some((config, username.map(|name| name.for_address(email))))
}

fn fill(app: &AppWindow, config: &AccountConfig, username: Option<&str>) {
    app.set_incoming_host(config.incoming_host.as_str().into());
    app.set_incoming_port(config.incoming_port.to_string().into());
    app.set_smtp_host(config.smtp_host.as_str().into());
    app.set_smtp_port(config.smtp_port.to_string().into());
    app.set_incoming_security(config.settings.connection.incoming_security.as_str().into());
    app.set_smtp_security(config.settings.connection.smtp_security.as_str().into());
    app.set_trusted_certificate_pem(
        config
            .settings
            .connection
            .trusted_certificate_pem
            .as_str()
            .into(),
    );
    FORM.with_borrow_mut(|form| form.servers = Some(config.clone()));
    fill_username(app, &config.email, username);
}

/// Fills in the file's sign-in name when it isn't the address itself, the
/// form's default, and the person hasn't typed one.
fn fill_username(app: &AppWindow, email: &str, username: Option<&str>) {
    let username = username
        .filter(|name| !name.eq_ignore_ascii_case(email.trim()))
        .map(str::to_owned);
    let current = app.get_account_username();
    let ours = FORM.with_borrow(|form| form.username.as_deref() == Some(current.as_str()));
    if current.is_empty() || ours {
        app.set_account_username(username.as_deref().unwrap_or_default().into());
        FORM.with_borrow_mut(|form| form.username = username);
    }
}

/// Takes back the servers and username last filled in, if the form still
/// shows them.
fn clear(app: &AppWindow) {
    let Some(protocol) = form_protocol(app) else {
        return;
    };
    let shows_last = FORM.with_borrow(|form| form.servers.is_some() || form.jmap_url.is_some())
        && takes_suggestion(app, protocol);
    if shows_last {
        if protocol == MailProtocol::Jmap {
            app.set_jmap_url("".into());
        } else {
            app.set_incoming_host("".into());
            app.set_incoming_port(standard_incoming_port(protocol).into());
            app.set_smtp_host("".into());
            app.set_smtp_port("465".into());
            app.set_incoming_security("tls".into());
            app.set_smtp_security("tls".into());
            app.set_trusted_certificate_pem("".into());
        }
        fill_username(app, "", None);
    }
    FORM.with_borrow_mut(|form| {
        form.servers = None;
        form.jmap_url = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use flectar_mail_core::accounts::autoconfig::MailServer;
    use i_slint_core::accessibility::{
        AccessibilityAction, AccessibleStringProperty, SupportedAccessibilityAction,
    };
    use i_slint_core::item_tree::ItemRc;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use std::ops::ControlFlow;

    /// Presses the last shown control with this label, which is the open
    /// form's. Hidden ones only measure the labels.
    fn press(app: &AppWindow, label: &str) {
        slint::platform::update_timers_and_animations();
        let window = i_slint_core::window::WindowInner::from_pub(app.window());
        let mut last = None;
        let _ = ItemRc::new_root(window.component()).visit_descendants(|item| {
            let named = item.accessible_string_property(AccessibleStringProperty::Label);
            if named.as_deref() == Some(label)
                && item.is_visible()
                && item
                    .supported_accessibility_actions()
                    .contains(SupportedAccessibilityAction::Default)
            {
                last = Some(item.clone());
            }
            ControlFlow::<()>::Continue(())
        });
        last.unwrap_or_else(|| panic!("no control is called {label:?}"))
            .accessible_action(&AccessibilityAction::Default);
        slint::platform::update_timers_and_animations();
    }

    fn server(host: &str, port: u16, security: ConnectionSecurity) -> MailServer {
        MailServer {
            host: host.into(),
            port,
            security,
            username: None,
            personal: false,
        }
    }

    fn imap_servers() -> Discovery {
        Discovery {
            source: Source::Provider,
            trusted: true,
            mail_host: None,
            provider_name: None,
            imap: Some(MailServer {
                username: Some("%EMAILLOCALPART%".into()),
                ..server("imap.example.org", 993, ConnectionSecurity::Tls)
            }),
            pop3: None,
            smtp: Some(server(
                "smtp.example.org",
                587,
                ConnectionSecurity::Starttls,
            )),
            jmap: None,
            caldav: None,
            carddav: None,
        }
    }

    #[test]
    fn addresses_are_looked_up_by_their_lowercase_domain() {
        assert_eq!(
            lookup_domain(" Ada@Example.ORG ").as_deref(),
            Some("example.org")
        );
        assert_eq!(lookup_domain("ada@localhost"), None);
        assert_eq!(lookup_domain("ada"), None);
        assert_eq!(lookup_domain("ada@example.org."), None);
    }

    #[test]
    fn found_servers_become_the_form_s_servers_for_its_protocol() {
        let discovery = imap_servers();
        let (config, username) =
            transport("ada@example.org", MailProtocol::Imap, &discovery).unwrap();
        assert_eq!(
            (config.incoming_host.as_str(), config.incoming_port),
            ("imap.example.org", 993)
        );
        assert_eq!(
            (config.smtp_host.as_str(), config.smtp_port),
            ("smtp.example.org", 587)
        );
        assert_eq!(
            config.settings.connection.incoming_security,
            ConnectionSecurity::Tls
        );
        assert_eq!(
            config.settings.connection.smtp_security,
            ConnectionSecurity::Starttls
        );
        assert_eq!(username.as_deref(), Some("ada"));
        // Nothing for a protocol the provider doesn't offer.
        assert!(transport("ada@example.org", MailProtocol::Pop3, &discovery).is_none());
    }

    fn headless() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let platform = crate::mail_window_tests::Headless(window);
        slint::platform::set_platform(Box::new(platform)).unwrap();
    }

    /// A new account's form, on the welcome screen, for ada@example.com. What
    /// it connects with is kept, protocol first and JMAP address last.
    fn new_form() -> (AppWindow, Rc<RefCell<Vec<[String; 3]>>>) {
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1320, 1600));
        app.set_startup_ready(true);
        app.show().unwrap();
        press(&app, "Connect another provider");
        app.set_account_email("ada@example.com".into());
        app.set_account_password("secret".into());
        let connected = Rc::new(RefCell::new(Vec::new()));
        let record = connected.clone();
        app.on_add_password_account(move |protocol, _, _, _, jmap, imap, _, _, _| {
            record
                .borrow_mut()
                .push([protocol, imap, jmap].map(String::from));
        });
        (app, connected)
    }

    /// The form waits for its lookup.
    fn begin_lookup(app: &AppWindow) {
        FORM.with_borrow_mut(|form| {
            form.found = Some(Found {
                domain: "example.com".into(),
                address: "ada@example.com".into(),
                ..Found::default()
            });
        });
        app.global::<AccountDiscovery>().set_state("looking".into());
    }

    fn servers_arrive(app: &AppWindow, servers: Option<Discovery>) {
        arrive(app, "ada@example.com", |found| {
            found.servers = Some(servers)
        });
    }

    fn jmap_arrives(app: &AppWindow, jmap: Option<JmapDiscovery>) {
        arrive(app, "ada@example.com", |found| found.jmap = Some(jmap));
    }

    fn state(app: &AppWindow) -> String {
        app.global::<AccountDiscovery>().get_state().into()
    }

    fn jmap(url: &str, source: DavSource) -> JmapDiscovery {
        JmapDiscovery {
            url: url.into(),
            host: "example.com".into(),
            domain: "example.com".into(),
            username: None,
            source,
            trusted: true,
            checked: true,
            bases: Vec::new(),
        }
    }

    /// A server DNS places outside the address's domain.
    fn outside(url: &str, host: &str) -> JmapDiscovery {
        JmapDiscovery {
            trusted: false,
            checked: false,
            host: host.into(),
            ..jmap(url, DavSource::Dns)
        }
    }

    /// The server that a redirect of the domain's own address led to.
    fn redirected() -> JmapDiscovery {
        JmapDiscovery {
            checked: true,
            source: DavSource::WellKnown,
            ..outside("https://api.hoster.example", "hoster.example")
        }
    }

    /// The JMAP form connects only once its address stands in the field, and
    /// once the person has confirmed a server that could be anyone's.
    #[test]
    fn no_password_goes_out_before_the_jmap_address_is_settled() {
        headless();
        let (app, connected) = new_form();
        let connect = || {
            press(&app, "Connect account");
            connected.borrow_mut().pop()
        };
        app.set_account_protocol("jmap".into());
        begin_lookup(&app);
        assert_eq!(connect(), None, "the lookup still runs");
        servers_arrive(&app, None);
        assert_eq!(state(&app), "looking");
        assert_eq!(connect(), None, "the lookup still runs");

        let found = outside("https://jmap.hoster.example", "hoster.example");
        jmap_arrives(&app, Some(found.clone()));
        assert_eq!(app.get_jmap_url(), "https://jmap.hoster.example");
        assert_eq!(connect(), None, "not confirmed");
        press(&app, "I checked this server and trust it");
        assert_eq!(connect(), None, "not asked yet");
        app.global::<AccountDiscovery>()
            .set_state("checking".into());
        assert_eq!(connect(), None, "being asked");

        // It leads to a server of another domain, which is shown first.
        let other = JmapDiscovery {
            checked: true,
            ..outside("https://api.other.example", "other.example")
        };
        apply_check(&app, &found, Some(other));
        assert_eq!(app.get_jmap_url(), "https://api.other.example");
        assert_eq!(connect(), None, "another server");
        press(&app, "I checked this server and trust it");
        assert_eq!(
            connect().unwrap(),
            ["jmap", "", "https://api.other.example"]
        );

        // One of the same domain is shown, and needs no second tick.
        let same = JmapDiscovery {
            url: "https://api.hoster.example".into(),
            checked: true,
            ..found.clone()
        };
        apply_check(&app, &found, Some(same));
        assert_eq!(
            connect().unwrap(),
            ["jmap", "", "https://api.hoster.example"]
        );

        // Without a JMAP server there the address goes again.
        apply_check(&app, &found, None);
        assert_eq!(app.get_jmap_url(), "");
        assert_eq!(state(&app), "none");
        app.hide().unwrap();
    }

    /// With nothing found, the domain's own address is asked while
    /// connecting. Where it leads to another domain, that server stands in the
    /// field and waits for the tick.
    #[test]
    fn a_server_found_while_connecting_is_confirmed_first() {
        headless();
        let (app, connected) = new_form();
        app.set_account_protocol("jmap".into());
        begin_lookup(&app);
        servers_arrive(&app, None);
        jmap_arrives(&app, None);
        assert_eq!(state(&app), "none");
        press(&app, "Connect account");
        assert_eq!(connected.borrow_mut().pop().unwrap(), ["jmap", "", ""]);

        led_elsewhere(&app, redirected());
        assert_eq!(app.get_jmap_url(), "https://api.hoster.example");
        assert_eq!(state(&app), "found");
        press(&app, "Connect account");
        assert_eq!(connected.borrow_mut().pop(), None, "not confirmed");
        press(&app, "I checked this server and trust it");
        assert_eq!(state(&app), "found", "it has answered already");
        press(&app, "Connect account");
        assert_eq!(
            connected.borrow_mut().pop().unwrap(),
            ["jmap", "", "https://api.hoster.example"]
        );

        // Found by the search it waits as well.
        app.set_jmap_url("".into());
        begin_lookup(&app);
        servers_arrive(&app, None);
        jmap_arrives(&app, Some(redirected()));
        assert_eq!(app.get_jmap_url(), "https://api.hoster.example");
        press(&app, "Connect account");
        assert_eq!(connected.borrow_mut().pop(), None, "not confirmed");
        assert_eq!(
            app.global::<AccountDiscovery>().get_mail_host(),
            "hoster.example"
        );

        // A server the person typed meanwhile stays.
        app.set_jmap_url("https://mail.example.net".into());
        led_elsewhere(&app, redirected());
        assert_eq!(app.get_jmap_url(), "https://mail.example.net");
        app.hide().unwrap();
    }

    /// The server filled in can lead to another domain when connecting. That
    /// one waits for a tick of its own.
    #[test]
    fn a_filled_in_server_that_leads_on_is_confirmed_again() {
        headless();
        let (app, connected) = new_form();
        app.set_account_protocol("jmap".into());
        begin_lookup(&app);
        servers_arrive(&app, None);
        jmap_arrives(&app, Some(redirected()));
        press(&app, "I checked this server and trust it");
        press(&app, "Connect account");
        assert!(connected.borrow_mut().pop().is_some());
        assert!(filled_in(&app.get_jmap_url()));
        let next = JmapDiscovery {
            url: "https://api.other.example".into(),
            host: "other.example".into(),
            ..redirected()
        };
        led_elsewhere(&app, next);
        assert_eq!(app.get_jmap_url(), "https://api.other.example");
        press(&app, "Connect account");
        assert_eq!(connected.borrow_mut().pop(), None, "not confirmed");
        app.hide().unwrap();
    }

    /// A form closed while it connects leaves the next one alone, and the
    /// address of an account that is edited is no suggestion.
    #[test]
    fn a_new_form_takes_nothing_from_the_one_before() {
        headless();
        let (app, _) = new_form();
        app.set_account_protocol("jmap".into());
        begin_lookup(&app);
        servers_arrive(&app, None);
        jmap_arrives(&app, Some(redirected()));
        let shown = app.get_jmap_url();
        stop();
        assert!(!filled_in(&shown), "the account's own address");
        app.set_jmap_url("".into());
        app.set_account_email("ada@example.org".into());
        led_elsewhere(&app, redirected());
        assert_eq!(app.get_jmap_url(), "", "another domain");
        app.hide().unwrap();
    }

    /// A slow JMAP server holds up neither the other servers nor a person who
    /// types an address.
    #[test]
    fn a_slow_jmap_server_holds_up_nobody() {
        headless();
        let (app, connected) = new_form();
        begin_lookup(&app);
        servers_arrive(&app, Some(imap_servers()));
        assert_eq!(state(&app), "found");
        assert_eq!(app.get_incoming_host(), "imap.example.org");
        app.set_account_username("ada lovelace".into());
        app.global::<AccountDiscovery>().set_confirmed(true);
        jmap_arrives(&app, Some(jmap("https://jmap.example.com", DavSource::Dns)));
        assert_eq!(app.get_account_username(), "ada lovelace");
        assert_eq!(app.get_jmap_url(), "");
        assert!(app.global::<AccountDiscovery>().get_confirmed());

        app.set_account_protocol("jmap".into());
        begin_lookup(&app);
        app.set_jmap_url("https://mail.example.net".into());
        press(&app, "Connect account");
        assert_eq!(
            connected.borrow_mut().pop().unwrap()[2],
            "https://mail.example.net"
        );
        jmap_arrives(&app, Some(jmap("https://jmap.example.com", DavSource::Dns)));
        assert_eq!(app.get_jmap_url(), "https://mail.example.net");
        assert_eq!(state(&app), "");
        app.hide().unwrap();
    }

    /// Suggests servers as the app does. The runtime never runs, so nothing is
    /// looked up.
    fn suggest_without_lookups(app: &AppWindow) -> tokio::runtime::Runtime {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (form, handle) = (app.as_weak(), runtime.handle().clone());
        app.on_suggest_account_settings(move |email| {
            suggest(&form.unwrap(), &[], &email, &handle);
        });
        runtime
    }

    /// Correcting the part before the @ starts nothing over, and the username
    /// goes with the address.
    #[test]
    fn a_corrected_address_keeps_the_search_and_its_servers() {
        headless();
        let (app, _) = new_form();
        let _runtime = suggest_without_lookups(&app);
        let correct = |email: &str| {
            app.set_account_email(email.into());
            app.invoke_suggest_account_settings(email.into());
        };
        begin_lookup(&app);
        let running = LOOKUP.load(Ordering::SeqCst);
        correct("ada.b@example.com");
        assert_eq!(state(&app), "looking");
        servers_arrive(&app, Some(imap_servers()));
        assert_eq!(app.get_account_username(), "ada");
        correct("ada.l@example.com");
        assert_eq!(state(&app), "found");
        assert_eq!(app.get_incoming_host(), "imap.example.org");
        assert_eq!(app.get_account_username(), "ada.l");
        press(&app, "POP3");
        assert_eq!(
            (state(&app).as_str(), app.get_incoming_host().as_str()),
            ("none", "")
        );
        press(&app, "IMAP");
        assert_eq!(app.get_incoming_host(), "imap.example.org");
        assert_eq!(LOOKUP.load(Ordering::SeqCst), running, "the same search");

        // A server named after the person belongs to one address.
        let imap = imap_servers();
        let named = Discovery {
            imap: imap.imap.clone().map(|imap| MailServer {
                personal: true,
                ..imap
            }),
            ..imap
        };
        begin_lookup(&app);
        let put = |found: &mut Found| found.servers = Some(Some(named.clone()));
        assert_eq!(arrive(&app, "ada@example.com", put), None);
        assert_eq!(state(&app), "found");
        assert_eq!(
            arrive(&app, "ada.l@example.com", put).as_deref(),
            Some("example.com")
        );
        correct("ada.m@example.com");
        assert_eq!(state(&app), "looking");
        assert_ne!(LOOKUP.load(Ordering::SeqCst), running, "a new search");
        app.hide().unwrap();
    }

    /// A corrected address starts with IMAP again, unless the person chose
    /// the protocol.
    #[test]
    fn another_domain_starts_with_imap_again() {
        headless();
        let (app, _) = new_form();
        let _runtime = suggest_without_lookups(&app);
        let only_jmap = || {
            begin_lookup(&app);
            servers_arrive(&app, None);
            jmap_arrives(
                &app,
                Some(jmap("https://jmap.example.com", DavSource::WellKnown)),
            );
        };
        only_jmap();
        assert_eq!(protocol(&app), "jmap");
        app.invoke_suggest_account_settings("bob@example.com".into());
        assert_eq!(protocol(&app), "jmap", "the same domain");
        app.invoke_suggest_account_settings("ada@example.org".into());
        assert_eq!(protocol(&app), "imap");
        assert_eq!(app.get_jmap_url(), "");
        assert_eq!(state(&app), "looking");

        only_jmap();
        press(&app, "JMAP");
        app.invoke_suggest_account_settings("ada@example.org".into());
        assert_eq!(protocol(&app), "jmap", "chosen by the person");
        app.hide().unwrap();
    }

    fn protocol(app: &AppWindow) -> String {
        app.get_account_protocol().into()
    }

    /// IMAP stays chosen where a domain has both, and one press changes the
    /// form to JMAP.
    #[test]
    fn jmap_is_offered_beside_the_other_servers() {
        headless();
        let (app, connected) = new_form();
        let _runtime = suggest_without_lookups(&app);
        let offers = || app.global::<AccountDiscovery>().get_offers_jmap();
        let found = jmap("https://jmap.example.com", DavSource::Dns);
        begin_lookup(&app);
        servers_arrive(&app, Some(imap_servers()));
        assert!(!offers());
        app.set_account_username("ada lovelace".into());
        app.global::<AccountDiscovery>().set_confirmed(true);
        jmap_arrives(&app, Some(found));
        assert!(offers());
        assert_eq!(protocol(&app), "imap");
        assert_eq!(app.get_incoming_host(), "imap.example.org");
        assert_eq!(app.get_account_username(), "ada lovelace");
        assert!(app.global::<AccountDiscovery>().get_confirmed());

        press(&app, "Use JMAP");
        assert!(!offers());
        assert_eq!(protocol(&app), "jmap");
        assert_eq!(app.get_account_password(), "secret");
        press(&app, "Connect account");
        assert_eq!(
            connected.borrow_mut().pop().unwrap()[2],
            "https://jmap.example.com"
        );
        // Back to IMAP the form has its servers, and doesn't ask again.
        press(&app, "IMAP");
        assert_eq!(app.get_incoming_host(), "imap.example.org");
        assert!(!offers());
        app.hide().unwrap();
    }

    /// JMAP is chosen by itself where a domain has nothing else. A POP3 server
    /// comes before it.
    #[test]
    fn jmap_is_chosen_only_without_another_server() {
        headless();
        let (app, _) = new_form();
        let found = jmap("https://jmap.example.com", DavSource::WellKnown);
        begin_lookup(&app);
        servers_arrive(&app, None);
        assert_eq!(state(&app), "looking", "JMAP may still be found");
        jmap_arrives(&app, Some(found.clone()));
        assert_eq!(protocol(&app), "jmap");
        assert_eq!(app.get_jmap_url(), "https://jmap.example.com");

        app.set_account_protocol("imap".into());
        begin_lookup(&app);
        servers_arrive(&app, None);
        jmap_arrives(&app, None);
        assert_eq!(protocol(&app), "imap");
        assert_eq!(state(&app), "none");

        begin_lookup(&app);
        let imap = imap_servers();
        let pop3 = Discovery {
            pop3: imap.imap.clone(),
            imap: None,
            ..imap
        };
        servers_arrive(&app, Some(pop3));
        jmap_arrives(&app, Some(found));
        assert_eq!(protocol(&app), "pop3");
        assert!(app.global::<AccountDiscovery>().get_offers_jmap());
        app.hide().unwrap();
    }

    /// Nothing changes under the hands of a person who has chosen a protocol
    /// or typed a server.
    #[test]
    fn a_chosen_protocol_and_typed_servers_stay() {
        headless();
        let (app, _) = new_form();
        let found = jmap("https://jmap.example.com", DavSource::WellKnown);
        let offers = || app.global::<AccountDiscovery>().get_offers_jmap();
        press(&app, "IMAP");
        begin_lookup(&app);
        servers_arrive(&app, None);
        assert_eq!(state(&app), "none");
        jmap_arrives(&app, Some(found.clone()));
        assert_eq!((protocol(&app).as_str(), offers()), ("imap", false));
        begin_lookup(&app);
        servers_arrive(&app, Some(imap_servers()));
        jmap_arrives(&app, Some(found.clone()));
        assert_eq!((protocol(&app).as_str(), offers()), ("imap", false));

        // A form that opens anew starts over.
        press(&app, "Back");
        press(&app, "Connect another provider");
        begin_lookup(&app);
        app.set_incoming_host("mail.example.net".into());
        servers_arrive(&app, None);
        jmap_arrives(&app, Some(found.clone()));
        assert_eq!((protocol(&app).as_str(), offers()), ("imap", false));
        assert_eq!(app.get_incoming_host(), "mail.example.net");

        app.set_incoming_host("".into());
        begin_lookup(&app);
        servers_arrive(&app, Some(imap_servers()));
        app.set_incoming_host("mail.example.net".into());
        jmap_arrives(&app, Some(found));
        assert!(!offers());
        app.hide().unwrap();
    }

    #[test]
    fn every_source_has_a_name() {
        let names = [
            DavSource::Config(Source::Provider),
            DavSource::Config(Source::Database),
            DavSource::Config(Source::MailHost),
            DavSource::Dns,
            DavSource::WellKnown,
        ]
        .map(source_name);
        assert_eq!(
            names,
            ["provider", "database", "mail-host", "dns", "website"]
        );
    }

    /// Settings and the welcome screen connect every Google address with
    /// Gmail's servers, a Google Workspace one on its own domain as well,
    /// also after another form had servers of its own (#1719).
    #[test]
    fn the_gmail_form_connects_with_gmails_servers() {
        headless();
        for (settings, other, gmail, leave) in [
            (true, "Add mail account", "Add Gmail", "Cancel"),
            (
                false,
                "Connect another provider",
                "Use a Gmail app password",
                "Back",
            ),
        ] {
            let app = AppWindow::new().unwrap();
            app.window().set_size(slint::PhysicalSize::new(1320, 1600));
            app.set_startup_ready(true);
            if settings {
                // With mail there is no welcome screen.
                app.global::<LocalMailUi>().set_account_id(1);
                app.set_settings_tab("Accounts".into());
                app.invoke_open_settings();
            }
            app.show().unwrap();
            let form = app.as_weak();
            app.global::<AccountDiscovery>()
                .on_use_gmail_servers(move || use_gmail_servers(&form.unwrap()));
            let connected = Rc::new(RefCell::new(Vec::new()));
            let record = connected.clone();
            app.on_add_password_account(
                move |protocol, email, username, password, _, imap, imap_port, smtp, smtp_port| {
                    record.borrow_mut().push(
                        [
                            protocol, email, username, password, imap, imap_port, smtp, smtp_port,
                        ]
                        .map(String::from),
                    );
                },
            );

            press(&app, other);
            press(&app, "POP3");
            app.set_incoming_host("mail.example.com".into());
            app.set_account_username("jane".into());
            press(&app, leave);
            for address in ["jane@example.com", "jane@googlemail.com"] {
                press(&app, gmail);
                app.set_account_email(address.into());
                app.set_account_password("app password".into());
                press(&app, "Connect account");
                assert_eq!(
                    connected.borrow_mut().pop().unwrap(),
                    [
                        "imap",
                        address,
                        "",
                        "app password",
                        "imap.gmail.com",
                        "993",
                        "smtp.gmail.com",
                        "465"
                    ],
                    "{gmail}"
                );
                assert_eq!(app.get_incoming_security(), "tls");
                assert_eq!(app.get_smtp_security(), "tls");
                press(&app, leave);
            }
            app.hide().unwrap();
        }
    }
}
