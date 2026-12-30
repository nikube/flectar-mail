use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::StatusCode;
use tokio::time::{Instant, sleep};
use url::Url;

use super::dav::DavSource;
use super::jmap::{
    Answer, JmapDiscovery, Questions, answered, check_jmap_with, discover_jmap_with,
    same_server_domain,
};
use super::{DavServer, Discovery, MailServer, Source};
use crate::models::ConnectionSecurity;
use crate::net::dns::Service;

const ADDRESS: &str = "ada@example.com";
const WEBSITE: &str = "https://example.com/.well-known/jmap";

/// What the servers of a test answer, by address, and what they were asked.
/// Every other address answers with a web page.
#[derive(Clone, Default)]
struct Servers {
    services: Vec<(&'static str, u16)>,
    answers: Vec<(&'static str, Option<Answer>)>,
    asked: Arc<Mutex<Vec<String>>>,
}

fn moved(to: &str) -> Option<Answer> {
    Some(Answer::Moved(to.into()))
}

impl Servers {
    fn services(mut self, services: &[(&'static str, u16)]) -> Self {
        self.services = services.to_vec();
        self
    }

    /// `None` for an address that never answers.
    fn answer(mut self, url: &'static str, answer: Option<Answer>) -> Self {
        self.answers.push((url, answer));
        self
    }

    fn jmap(self, url: &'static str) -> Self {
        self.answer(url, Some(Answer::Jmap))
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn questions(&self) -> Questions<'static> {
        let services = self.services.clone();
        let (answers, asked) = (self.answers.clone(), self.asked.clone());
        Questions {
            services: Box::new(move |domain| {
                assert!(["example.com", "eu.org"].contains(&domain.as_str()));
                let services = services
                    .iter()
                    .map(|&(target, port)| Service {
                        priority: 0,
                        weight: 0,
                        port,
                        target: target.into(),
                    })
                    .collect::<Vec<_>>();
                Box::pin(async move { (!services.is_empty()).then_some(services) })
            }),
            ask: Box::new(move |url: Url| {
                asked.lock().unwrap().push(url.to_string());
                let answer = answers
                    .iter()
                    .find(|(known, _)| *known == url.as_str())
                    .map_or(Some(Answer::Other), |(_, answer)| answer.clone());
                Box::pin(async move {
                    match answer {
                        Some(answer) => Some(answer),
                        None => pending().await,
                    }
                })
            }),
        }
    }

    async fn find(&self, config: Option<Discovery>) -> Option<JmapDiscovery> {
        discover_jmap_with(ADDRESS, async { config }, &self.questions()).await
    }
}

fn file(source: Source, trusted: bool, jmap: &str) -> Option<Discovery> {
    Some(Discovery {
        source,
        trusted,
        mail_host: (source == Source::MailHost).then(|| "hoster.example".into()),
        provider_name: None,
        imap: None,
        pop3: None,
        smtp: None,
        jmap: Some(DavServer {
            url: jmap.into(),
            username: Some("ada".into()),
            personal: false,
        }),
        caldav: None,
        carddav: None,
    })
}

#[tokio::test(start_paused = true)]
async fn the_file_comes_before_dns_and_dns_before_the_website() {
    let all = Servers::default()
        .services(&[("dns.example.com", 443)])
        .jmap("https://file.example.com/.well-known/jmap")
        .jmap("https://dns.example.com/.well-known/jmap")
        .jmap(WEBSITE);
    let config = file(
        Source::Provider,
        true,
        "https://file.example.com/.well-known/jmap",
    );
    let found = all.find(config.clone()).await.unwrap();
    assert_eq!(found.url, "https://file.example.com");
    assert_eq!(found.username, Some("ada".into()));
    assert_eq!(found.source, DavSource::Config(Source::Provider));
    // The file may come last, and is still the one that counts.
    let slow = async {
        sleep(Duration::from_secs(9)).await;
        config
    };
    let found = discover_jmap_with(ADDRESS, slow, &all.questions()).await;
    assert_eq!(found.unwrap().url, "https://file.example.com");

    let found = all.find(None).await.unwrap();
    assert_eq!(found.url, "https://dns.example.com");
    assert_eq!(found.source, DavSource::Dns);
    assert!(found.trusted && found.checked, "a server in the domain");
    assert_eq!(found.host, "example.com");

    let found = Servers::default().jmap(WEBSITE).find(None).await.unwrap();
    assert_eq!(found.url, "https://example.com");
    assert_eq!(found.source, DavSource::WellKnown);
    assert!(found.trusted && found.checked);
}

/// Many websites answer every address with a page.
#[tokio::test(start_paused = true)]
async fn a_website_that_answers_everything_is_no_jmap_server() {
    let pages = Servers::default().services(&[("mail.example.com", 443)]);
    let config = file(Source::Provider, true, "https://jmap.example.com/session");
    assert_eq!(pages.find(config).await, None);
    assert_eq!(pages.find(None).await, None);

    let page = b"<!doctype html><title>Welcome</title>";
    assert_eq!(answered(StatusCode::OK, page), Answer::Other);
    assert_eq!(answered(StatusCode::OK, b"{\"ok\":true}"), Answer::Other);
    assert_eq!(answered(StatusCode::OK, b""), Answer::Other);
    assert_eq!(answered(StatusCode::NOT_FOUND, page), Answer::Other);
    let session = br#"{"capabilities":{"urn:ietf:params:jmap:core":{}},"apiUrl":"/api"}"#;
    assert_eq!(answered(StatusCode::OK, session), Answer::Jmap);
    assert_eq!(answered(StatusCode::FORBIDDEN, session), Answer::Other);
    assert_eq!(answered(StatusCode::UNAUTHORIZED, b""), Answer::Jmap);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_never_answers_gives_way_to_the_next() {
    let servers = Servers::default()
        .services(&[("slow.example.com", 443)])
        .answer("https://slow.example.com/.well-known/jmap", None)
        .jmap(WEBSITE);
    let started = Instant::now();
    let found = servers.find(None).await.unwrap();
    assert_eq!(found.source, DavSource::WellKnown);
    assert_eq!(started.elapsed().as_secs(), 10);
}

/// The first server is asked first, and the next one when it has nothing.
#[tokio::test(start_paused = true)]
async fn the_servers_of_the_records_are_tried_in_their_order() {
    let servers = Servers::default()
        .services(&[("one.example.com", 443), ("two.example.com", 8443)])
        .jmap("https://two.example.com:8443/.well-known/jmap");
    let found = servers.find(None).await.unwrap();
    assert_eq!(found.url, "https://two.example.com:8443");
}

/// A server elsewhere isn't contacted before the person confirms it, as for
/// calendars and contacts.
#[tokio::test(start_paused = true)]
async fn a_server_outside_the_domain_is_asked_only_once_confirmed() {
    let servers = Servers::default()
        .services(&[("jmap.hoster.co.uk", 443)])
        .jmap("https://jmap.hoster.co.uk/.well-known/jmap");
    let found = servers.find(None).await.unwrap();
    assert_eq!(found.url, "https://jmap.hoster.co.uk");
    assert_eq!(found.host, "hoster.co.uk");
    assert!(!found.trusted && !found.checked);
    let asked = servers.asked();
    assert!(!asked.iter().any(|url| url.contains("hoster")), "{asked:?}");

    let checked = check_jmap_with(&found, &servers.questions()).await.unwrap();
    assert_eq!(checked.url, found.url);
    assert!(checked.checked && !checked.trusted);
    let page = Servers::default();
    assert_eq!(check_jmap_with(&found, &page.questions()).await, None);

    // The same for a file that could have been changed on the way. A server
    // in the domain proves itself, however the file came.
    let inside = Servers::default().jmap("https://jmap.example.com/.well-known/jmap");
    let config = file(Source::Provider, false, "https://jmap.example.com");
    assert!(inside.find(config).await.unwrap().trusted);
    for source in [Source::Provider, Source::MailHost] {
        let servers = Servers::default();
        let config = file(source, false, "https://jmap.hoster.example/session");
        let found = servers.find(config).await.unwrap();
        assert_eq!(found.url, "https://jmap.hoster.example");
        assert!(!found.trusted && !found.checked);
        let asked = servers.asked();
        assert!(!asked.iter().any(|url| url.contains("hoster")), "{asked:?}");
    }
}

/// The address found names the host the password goes to, as connecting
/// follows the same redirects.
/// Many people have names of their own under a shared domain, so for an
/// address directly at one a server below it is no server of the domain.
#[tokio::test(start_paused = true)]
async fn a_server_below_a_shared_domain_is_confirmed() {
    let find = async |servers: &Servers, config: Option<Discovery>| {
        discover_jmap_with("ada@eu.org", async { config }, &servers.questions()).await
    };
    let url = "https://jmap.club.eu.org";
    let named = Servers::default().jmap("https://jmap.club.eu.org/.well-known/jmap");
    let dns = named.clone().services(&[("jmap.club.eu.org", 443)]);
    for (servers, config) in [(&dns, None), (&named, file(Source::Provider, false, url))] {
        let found = find(servers, config).await.unwrap();
        assert_eq!(
            (found.url.as_str(), found.host.as_str()),
            (url, "club.eu.org")
        );
        assert!(!found.trusted && !found.checked);
        let asked = servers.asked();
        assert!(!asked.iter().any(|url| url.contains("club")), "{asked:?}");
    }
    let mail = mail_file(Source::Provider, false, "jmap.club.eu.org");
    assert_eq!(find(&named, mail).await, None);

    // A file over HTTPS vouches for it, and the domain for itself.
    let found = find(&named, file(Source::Provider, true, url)).await;
    assert!(found.unwrap().trusted);
    let website = Servers::default().jmap("https://eu.org/.well-known/jmap");
    assert!(find(&website, None).await.unwrap().trusted);
}

#[tokio::test(start_paused = true)]
async fn a_redirect_shows_the_host_that_takes_the_password() {
    let servers = Servers::default()
        .answer(WEBSITE, moved("https://api.hoster.example/session"))
        .answer(
            "https://api.hoster.example/.well-known/jmap",
            moved("/session"),
        )
        .jmap("https://api.hoster.example/session");
    let found = servers.find(None).await.unwrap();
    assert_eq!(found.url, "https://api.hoster.example");
    assert_eq!(found.host, "hoster.example");
    assert!(!found.trusted && found.checked, "another domain");

    // On the same host the address stays the one that was asked.
    let servers = Servers::default()
        .answer(WEBSITE, moved("/jmap/session"))
        .jmap("https://example.com/jmap/session");
    let found = servers.find(None).await.unwrap();
    assert_eq!(found.url, "https://example.com");

    // Another host has to publish the same Session itself, over HTTPS.
    let elsewhere = Servers::default()
        .answer(WEBSITE, moved("https://api.hoster.example/session"))
        .jmap("https://api.hoster.example/session");
    assert_eq!(elsewhere.find(None).await, None);
    let plain = Servers::default().answer(WEBSITE, moved("http://example.com/session"));
    assert_eq!(plain.find(None).await, None);
    let round = Servers::default().answer(WEBSITE, moved("/.well-known/jmap"));
    assert_eq!(round.find(None).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_server_can_lead_to_another_one() {
    let servers = Servers::default()
        .services(&[("jmap.hoster.example", 443)])
        .answer(
            "https://jmap.hoster.example/.well-known/jmap",
            moved("https://api.other.example/session"),
        )
        .answer(
            "https://api.other.example/.well-known/jmap",
            moved("/session"),
        )
        .jmap("https://api.other.example/session");
    let found = servers.find(None).await.unwrap();
    let checked = check_jmap_with(&found, &servers.questions()).await.unwrap();
    assert_eq!(checked.url, "https://api.other.example");
    assert_eq!(checked.host, "other.example");
    assert!(!checked.trusted);
    assert!(!same_server_domain(&found.url, &checked.url));
    assert!(same_server_domain(
        "https://jmap.hoster.example",
        "https://api.hoster.example:8443/mail"
    ));
    assert!(!same_server_domain("", ""));
}

/// Whichever way led there, a redirect to a server of another domain is for
/// the person to confirm. One to the address's own domain is not.
#[tokio::test(start_paused = true)]
async fn every_redirect_to_another_domain_is_confirmed() {
    let dns = &[("dns.example.com", 443)];
    let ways = [
        ("https://example.com", &[][..], None),
        ("https://dns.example.com", &dns[..], None),
        (
            "https://file.hoster.example",
            &[][..],
            file(Source::Provider, true, "https://file.hoster.example"),
        ),
        (
            "https://imap.hoster.example",
            &[][..],
            mail_file(Source::Provider, true, "imap.hoster.example"),
        ),
    ];
    for (way, services, config) in ways {
        for (target, trusted) in [
            ("https://api.other.example", false),
            ("https://jmap.example.com", true),
        ] {
            let mut servers = Servers::default().services(services);
            let start = format!("{way}/.well-known/jmap").leak();
            let end = format!("{target}/.well-known/jmap").leak();
            servers = servers.answer(start, moved(end)).jmap(end);
            let found = servers.find(config.clone()).await.unwrap();
            assert_eq!(found.url, target, "{way}");
            assert_eq!((found.trusted, found.checked), (trusted, true), "{way}");
        }
    }
}

/// DNS proves less than a server that answers, so an outside server it names
/// is offered only when nobody else has JMAP.
#[tokio::test(start_paused = true)]
async fn an_unasked_server_gives_way_to_one_that_answers() {
    let dns = Servers::default().services(&[("old.hoster.example", 443)]);
    let config = mail_file(Source::Provider, true, "mail.example.com");
    let found = dns.find(config.clone()).await.unwrap();
    assert_eq!(found.url, "https://old.hoster.example");
    assert!(!found.checked);

    let mail = dns
        .clone()
        .jmap("https://mail.example.com/.well-known/jmap");
    let found = mail.find(config.clone()).await.unwrap();
    assert_eq!(found.url, "https://mail.example.com");
    let website = dns.clone().jmap(WEBSITE);
    assert_eq!(
        website.find(config).await.unwrap().url,
        "https://example.com"
    );

    // Nor does it hide a later record in the domain.
    let both = Servers::default()
        .services(&[("old.hoster.example", 443), ("new.example.com", 443)])
        .jmap("https://new.example.com/.well-known/jmap");
    let found = both.find(None).await.unwrap();
    assert_eq!(found.url, "https://new.example.com");
}

/// The search ends after 20 seconds with what has answered by then.
#[tokio::test(start_paused = true)]
async fn silent_servers_hold_the_search_up_only_so_long() {
    let silent = Servers::default()
        .services(&[
            ("one.example.com", 443),
            ("two.example.com", 443),
            ("three.example.com", 443),
        ])
        .answer("https://one.example.com/.well-known/jmap", None)
        .answer("https://two.example.com/.well-known/jmap", None)
        .answer("https://three.example.com/.well-known/jmap", None);
    let started = Instant::now();
    assert_eq!(silent.find(None).await, None);
    assert_eq!(started.elapsed().as_secs(), 20);
    let found = silent.jmap(WEBSITE).find(None).await.unwrap();
    assert_eq!(found.source, DavSource::WellKnown);
    assert_eq!(started.elapsed().as_secs(), 40);
}

/// A server whose address has the person's in it would learn it from the
/// question.
#[tokio::test(start_paused = true)]
async fn a_server_named_after_the_person_is_not_asked() {
    let servers = Servers::default();
    let config = file(Source::Provider, true, "https://jmap.example.com/ada").map(|file| {
        let jmap = file.jmap.map(|jmap| DavServer {
            personal: true,
            ..jmap
        });
        let mail = mail_file(Source::Provider, true, "ada.example.com").unwrap();
        let imap = mail.imap.map(|imap| MailServer {
            personal: true,
            ..imap
        });
        Discovery { jmap, imap, ..file }
    });
    assert_eq!(servers.find(config).await, None);
    assert_eq!(servers.asked(), [WEBSITE]);
}

/// A file can name the Session itself, which connecting finds through the
/// server's well-known address, or a server below a path.
#[tokio::test(start_paused = true)]
async fn a_file_can_name_the_session_or_a_path() {
    let servers = Servers::default()
        .answer(
            "https://jmap.example.com/.well-known/jmap",
            moved("/session"),
        )
        .jmap("https://jmap.example.com/session");
    let config = file(Source::Provider, true, "https://jmap.example.com/session");
    let found = servers.find(config).await.unwrap();
    assert_eq!(found.url, "https://jmap.example.com");

    let below = Servers::default().jmap("https://example.com/mail/.well-known/jmap");
    for entry in [
        "https://example.com/mail",
        "https://example.com/mail/jmap",
        "https://example.com/mail/.well-known/jmap",
    ] {
        let config = file(Source::Provider, true, entry);
        let found = below.find(config).await.unwrap();
        assert_eq!(found.url, "https://example.com/mail", "{entry}");
    }
}

/// A file that names a mail server and no JMAP, as most do.
fn mail_file(source: Source, trusted: bool, host: &str) -> Option<Discovery> {
    let imap = MailServer {
        host: host.into(),
        port: 993,
        security: ConnectionSecurity::Tls,
        username: Some("ada".into()),
        personal: false,
    };
    file(source, trusted, "").map(|file| Discovery {
        imap: Some(imap),
        jmap: None,
        ..file
    })
}

/// The mail server has JMAP, which neither the file nor DNS names, and the
/// domain's website is somebody else's.
#[tokio::test(start_paused = true)]
async fn the_mail_server_itself_is_asked_last() {
    let servers = Servers::default()
        .answer(
            "https://mail.example.com/.well-known/jmap",
            moved("/jmap/session"),
        )
        .jmap("https://mail.example.com/jmap/session");
    let config = mail_file(Source::Provider, true, "mail.example.com");
    let found = servers.find(config.clone()).await.unwrap();
    assert_eq!(found.url, "https://mail.example.com");
    assert_eq!(found.username, Some("ada".into()));
    assert_eq!(found.source, DavSource::Config(Source::Provider));
    assert!(found.trusted && found.checked);

    // What the domain publishes comes first.
    let website = servers.clone().jmap(WEBSITE);
    let found = website.find(config).await.unwrap();
    assert_eq!(found.source, DavSource::WellKnown);
    assert_eq!(website.asked().last().unwrap(), WEBSITE);

    // A server in the domain needs no confirming, however the file came.
    let config = mail_file(Source::Provider, false, "mail.example.com");
    assert!(servers.find(config).await.unwrap().trusted);
    let pop3 = mail_file(Source::Database, true, "mail.example.com").map(|file| Discovery {
        pop3: file.imap.clone(),
        imap: None,
        ..file
    });
    let found = servers.find(pop3).await.unwrap();
    assert_eq!(found.source, DavSource::Config(Source::Database));
}

/// A mail server without JMAP is never offered, and one that has to be
/// confirmed isn't asked.
#[tokio::test(start_paused = true)]
async fn a_mail_server_is_offered_only_once_it_has_answered() {
    let page = Servers::default();
    let config = mail_file(Source::Provider, true, "mail.example.com");
    assert_eq!(page.find(config).await, None);

    let servers = Servers::default().jmap("https://imap.hoster.example/.well-known/jmap");
    for source in [Source::Provider, Source::MailHost] {
        let config = mail_file(source, false, "imap.hoster.example");
        assert_eq!(servers.find(config).await, None);
    }
    let asked = servers.asked();
    assert!(!asked.iter().any(|url| url.contains("hoster")), "{asked:?}");
    // A file over HTTPS vouches for its servers.
    let config = mail_file(Source::Provider, true, "imap.hoster.example");
    let found = servers.find(config).await.unwrap();
    assert_eq!(found.url, "https://imap.hoster.example");
}

/// Nothing about the person is part of a question.
#[tokio::test(start_paused = true)]
async fn the_questions_carry_only_the_domain() {
    let servers = Servers::default().services(&[("mail.example.com", 443)]);
    servers.find(None).await;
    let mut asked = servers.asked();
    asked.sort();
    assert_eq!(
        asked,
        [WEBSITE, "https://mail.example.com/.well-known/jmap"]
    );
}
