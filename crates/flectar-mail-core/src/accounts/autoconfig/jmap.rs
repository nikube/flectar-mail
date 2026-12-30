//! Where a new account's JMAP server is, from its email address: the entry
//! in the provider's configuration file, then the domain's `_jmap._tcp` SRV
//! record, then the domain's own well-known address (RFC 8620 section 2.2).
//! After those the mail server the file names is asked, since many files
//! leave JMAP out and a domain's website is often on another server.
//!
//! They are looked up beside the file, so the other servers never wait for
//! this one, and an address counts only once a JMAP server has answered
//! there. A server that could be anyone's isn't contacted before the person
//! confirms it, as for calendars and contacts (RFC 6764 section 8), and is
//! checked then. So is one of another domain that a redirect leads to. No
//! question carries the email address or a password.

use std::{future::Future, time::Duration};

use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use reqwest::{StatusCode, header};
use url::Url;

use super::dav::{DavSource, MAX_REDIRECTS, PROBE_TIMEOUT, Pending, belongs_to, registrable};
use super::{Discovery, SignInName, split_address};
use crate::jmap::client::normalize_base_url;
use crate::net::dns;

/// How long one place may take to answer, with all its redirects.
const PLACE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the whole search may take. A form with JMAP chosen waits for it.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
/// How many of the servers a domain's records name are tried.
const MAX_SERVERS: usize = 3;
/// More than a Session lists for hundreds of shared accounts.
const MAX_SESSION_BYTES: usize = 1024 * 1024;

/// The JMAP server found for an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JmapDiscovery {
    /// The address to connect to, on the host that takes the password.
    pub url: String,
    /// The registrable domain of the server at `url`.
    pub host: String,
    /// The email address's domain.
    pub domain: String,
    /// The sign-in name, when a configuration file gives one.
    pub username: Option<SignInName>,
    pub source: DavSource,
    /// False for a server of another domain that nothing vouches for, so the
    /// person confirms it before connecting.
    pub trusted: bool,
    /// Whether a JMAP server answered at `url`. One that has to be confirmed
    /// is asked by [`check_jmap`] afterwards, unless a redirect led to it.
    pub checked: bool,
    /// The addresses [`check_jmap`] asks for this server, in order.
    pub bases: Vec<Url>,
}

impl JmapDiscovery {
    /// The server that answered at `url`, after a question for `domain`. This
    /// is the only place that decides who confirms an answer, whichever way
    /// led to it: a redirect to a server of another domain is never trusted.
    /// `named` is the address the question began with, when something
    /// trustworthy names it or the person has seen it.
    pub(crate) fn answered(
        domain: &str,
        named: Option<&Url>,
        url: &Url,
        source: DavSource,
    ) -> Self {
        let host = server_domain(url);
        Self {
            trusted: host == registrable(domain)
                || named.is_some_and(|named| host == server_domain(named)),
            url: shown(url),
            host,
            domain: domain.to_owned(),
            username: None,
            source,
            checked: true,
            bases: Vec::new(),
        }
    }

    /// Whether this was found for the domain of `address`.
    pub fn is_for(&self, address: &str) -> bool {
        split_address(address).is_some_and(|(_, domain)| domain == self.domain)
    }

    /// The server at `bases` that the person confirms before it is asked.
    fn unasked(domain: &str, bases: Vec<Url>, source: DavSource) -> Option<Self> {
        let first = bases.first()?;
        Some(Self {
            url: shown(first),
            host: server_domain(first),
            domain: domain.to_owned(),
            username: None,
            source,
            trusted: false,
            checked: false,
            bases,
        })
    }
}

/// What an address answers to somebody who hasn't signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// It asks to sign in, or gives a Session.
    Jmap,
    /// A redirect to this `Location`.
    Moved(String),
    /// Anything else, such as a website's page.
    Other,
}

/// The questions this lookup asks, apart for tests.
pub(crate) struct Questions<'a> {
    /// The servers a domain's SRV records name, in the order to try them.
    pub services: Box<dyn Fn(String) -> Pending<'a, Vec<dns::Service>> + Send + Sync + 'a>,
    /// What an HTTPS address answers, or `None` when nothing does.
    pub ask: Box<dyn Fn(Url) -> Pending<'a, Answer> + Send + Sync + 'a>,
}

/// Looks up the servers for `address`. The mail servers go to `servers` and
/// the JMAP server to `jmap`, each as soon as it is known.
pub async fn discover_account(
    address: &str,
    servers: impl FnOnce(Option<&Discovery>) + Send,
    jmap: impl FnOnce(Option<JmapDiscovery>) + Send,
) {
    let config = async {
        let found = super::discover(address).await;
        servers(found.as_ref());
        found
    }
    .shared();
    let questions = questions();
    let search = async {
        jmap(discover_jmap_with(address, config.clone(), &questions).await);
    };
    futures::join!(config.clone(), search);
}

fn questions() -> Questions<'static> {
    let client = super::dav::probe_client().ok();
    Questions {
        services: Box::new(|domain| {
            Box::pin(async move {
                if !super::dns_allowed(&domain) {
                    return None;
                }
                dns::services_in_order("_jmap._tcp", &domain).await
            })
        }),
        ask: Box::new(move |url| {
            let client = client.clone();
            Box::pin(async move { ask(&client?, url).await })
        }),
    }
}

/// The first place in order at which a JMAP server answers. All that can name
/// one are asked at once, and an answer counts once every place above it is
/// through. The mail server is asked after them. A server that has to be
/// confirmed before it is asked comes last, as nothing shows yet that it has
/// JMAP. When the time for the search is up, what has answered by then counts.
pub(crate) async fn discover_jmap_with(
    address: &str,
    config: impl Future<Output = Option<Discovery>> + Send,
    questions: &Questions<'_>,
) -> Option<JmapDiscovery> {
    let (_, domain) = split_address(address)?;
    let config = config.shared();
    let file = config.clone();
    let places = [
        async { from_config(&file.await?, &domain, questions).await }.boxed(),
        from_dns(&domain, questions).boxed(),
        from_website(&domain, questions).boxed(),
    ];
    let mut results: [Option<Option<JmapDiscovery>>; 3] = Default::default();
    let search = async {
        let mut pending = places
            .into_iter()
            .enumerate()
            .map(|(index, place)| async move { (index, place.await) })
            .collect::<FuturesUnordered<_>>();
        while let Some((index, found)) = pending.next().await {
            results[index] = Some(found);
            let through = results.iter().map_while(Option::as_ref).flatten();
            if let Some(found) = through.clone().find(|found| found.checked) {
                return Some(found.clone());
            }
        }
        from_mail_server(&config.await?, &domain, questions).await
    };
    if let Ok(Some(found)) = tokio::time::timeout(SEARCH_TIMEOUT, search).await {
        return Some(found);
    }
    let found = results.into_iter().flatten().flatten().collect::<Vec<_>>();
    let answered = found.iter().find(|found| found.checked);
    answered.or(found.first()).cloned()
}

/// Asks the server the person confirmed whether it is a JMAP server. What
/// comes back names the host that takes the password, which can be another
/// one after a redirect. The person confirms that one too when its
/// registrable domain differs.
pub async fn check_jmap(found: &JmapDiscovery) -> Option<JmapDiscovery> {
    check_jmap_with(found, &questions()).await
}

pub(crate) async fn check_jmap_with(
    found: &JmapDiscovery,
    questions: &Questions<'_>,
) -> Option<JmapDiscovery> {
    let (_, url) = first_answering(&found.bases, questions).await?;
    Some(JmapDiscovery {
        username: found.username.clone(),
        bases: found.bases.clone(),
        ..JmapDiscovery::answered(&found.domain, None, &url, found.source)
    })
}

/// The registrable domain of the server at `url`.
fn server_domain(url: &Url) -> String {
    registrable(url.host_str().unwrap_or_default())
}

/// Whether both addresses are on servers of one registrable domain.
pub fn same_server_domain(one: &str, other: &str) -> bool {
    match (Url::parse(one), Url::parse(other)) {
        (Ok(one), Ok(other)) => server_domain(&one) == server_domain(&other),
        _ => false,
    }
}

/// A server at `bases`, asked now if it needs no confirming: something
/// trustworthy names it, or it's in the address's domain and proves itself
/// with that domain's certificate.
async fn server(
    domain: &str,
    bases: Vec<Url>,
    source: DavSource,
    named: bool,
    questions: &Questions<'_>,
) -> Option<JmapDiscovery> {
    if !named && !belongs_to(bases.first()?.host_str()?, domain) {
        return JmapDiscovery::unasked(domain, bases, source);
    }
    let (base, url) = first_answering(&bases, questions).await?;
    let named = named.then_some(base);
    Some(JmapDiscovery::answered(domain, named, &url, source))
}

/// The file's JMAP server. One whose address has the person's in it is left
/// out, since asking there would send it before they connect.
async fn from_config(
    discovery: &Discovery,
    domain: &str,
    questions: &Questions<'_>,
) -> Option<JmapDiscovery> {
    let entry = discovery.jmap.as_ref().filter(|entry| !entry.personal)?;
    let source = DavSource::Config(discovery.source);
    let bases = entry_bases(&entry.url)?;
    Some(JmapDiscovery {
        username: entry.username.clone(),
        ..server(domain, bases, source, discovery.trusted, questions).await?
    })
}

/// The first server in the records' order that answers. A server outside the
/// domain could be anyone's (RFC 6764 section 8), so the first of those is
/// kept for when none answers.
async fn from_dns(domain: &str, questions: &Questions<'_>) -> Option<JmapDiscovery> {
    let services = (questions.services)(domain.to_owned()).await?;
    let mut outside = None;
    for service in services.into_iter().take(MAX_SERVERS) {
        let Ok(base) = Url::parse(&format!("https://{}:{}", service.target, service.port)) else {
            continue;
        };
        match server(domain, vec![base], DavSource::Dns, false, questions).await {
            Some(found) if found.checked => return Some(found),
            found => outside = outside.or(found),
        }
    }
    outside
}

async fn from_website(domain: &str, questions: &Questions<'_>) -> Option<JmapDiscovery> {
    let base = Url::parse(&format!("https://{domain}")).ok()?;
    server(domain, vec![base], DavSource::WellKnown, true, questions).await
}

/// The file's mail server, when JMAP answers there too. Nothing says that it
/// has JMAP, so it is asked only where its address needs no confirming, and
/// never shown unasked.
async fn from_mail_server(
    discovery: &Discovery,
    domain: &str,
    questions: &Questions<'_>,
) -> Option<JmapDiscovery> {
    let mail = discovery.imap.as_ref().or(discovery.pop3.as_ref())?;
    if mail.host == domain || mail.personal {
        return None;
    }
    let base = Url::parse(&format!("https://{}", mail.host)).ok()?;
    let source = DavSource::Config(discovery.source);
    let found = server(domain, vec![base], source, discovery.trusted, questions).await?;
    found.checked.then(|| JmapDiscovery {
        username: mail.username.clone(),
        ..found
    })
}

/// The addresses to connect to that a file's entry can mean. It names the
/// well-known address or the Session itself, which the server's own
/// well-known address leads to.
fn entry_bases(entry: &str) -> Option<Vec<Url>> {
    let named = Url::parse(entry).ok()?;
    let base = Url::parse(&normalize_base_url(entry, "").ok()?).ok()?;
    if base.path().trim_end_matches('/') != named.path().trim_end_matches('/') {
        return Some(vec![base]);
    }
    let mut bases = vec![origin(&base), base];
    bases.dedup();
    Some(bases)
}

/// The first of `bases` at which a JMAP server answers, and the address to
/// connect to for it.
async fn first_answering<'a>(
    bases: &'a [Url],
    questions: &Questions<'_>,
) -> Option<(&'a Url, Url)> {
    let asked = async {
        for base in bases {
            if let Some(url) = answering(base, questions).await {
                return Some((base, url));
            }
        }
        None
    };
    tokio::time::timeout(PLACE_TIMEOUT, asked).await.ok()?
}

/// The address as the form shows it.
fn shown(url: &Url) -> String {
    url.as_str().trim_end_matches('/').to_owned()
}

/// Where connecting to `base` signs in, when a JMAP server answers there.
/// As when connecting, another host counts only if its own well-known
/// address leads to the same Session.
async fn answering(base: &Url, questions: &Questions<'_>) -> Option<Url> {
    let found = session(base, questions).await?;
    if found.origin() == base.origin() {
        return Some(base.clone());
    }
    let target = origin(&found);
    (session(&target, questions).await? == found).then_some(target)
}

/// The Session address the well-known address under `base` leads to.
async fn session(base: &Url, questions: &Questions<'_>) -> Option<Url> {
    let path = base.path().trim_end_matches('/');
    let mut current = base.join(&format!("{path}/.well-known/jmap")).ok()?;
    for _ in 0..=MAX_REDIRECTS {
        let location = match (questions.ask)(current.clone()).await? {
            Answer::Jmap => return Some(current),
            Answer::Moved(location) => location,
            Answer::Other => return None,
        };
        current = current.join(&location).ok()?;
        if current.scheme() != "https"
            || !current.username().is_empty()
            || current.password().is_some()
            || current.fragment().is_some()
        {
            return None;
        }
    }
    None
}

fn origin(url: &Url) -> Url {
    let mut origin = url.clone();
    origin.set_path("");
    origin.set_query(None);
    origin.set_fragment(None);
    origin
}

async fn ask(client: &reqwest::Client, url: Url) -> Option<Answer> {
    let response = client
        .get(url)
        .header(header::ACCEPT, "application/json")
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        .ok()?;
    let status = response.status();
    if status.is_redirection() {
        let location = response.headers().get(header::LOCATION)?;
        return Some(Answer::Moved(location.to_str().ok()?.to_owned()));
    }
    if status != StatusCode::OK {
        return Some(answered(status, &[]));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        body.extend_from_slice(&chunk.ok()?);
        if body.len() > MAX_SESSION_BYTES {
            return Some(Answer::Other);
        }
    }
    Some(answered(status, &body))
}

/// Whether an answer without a redirect is a JMAP server's. Many websites
/// answer every address with a page, so a 200 counts only with a Session
/// (RFC 8620 section 2).
pub(crate) fn answered(status: StatusCode, body: &[u8]) -> Answer {
    let session = || {
        serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|session| {
            session["capabilities"]["urn:ietf:params:jmap:core"].is_object()
                && session["apiUrl"].is_string()
        })
    };
    if status == StatusCode::UNAUTHORIZED || (status == StatusCode::OK && session()) {
        Answer::Jmap
    } else {
        Answer::Other
    }
}
