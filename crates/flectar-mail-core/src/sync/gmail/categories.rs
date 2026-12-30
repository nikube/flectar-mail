//! Which mail of the Inbox is in Gmail's categories (#2002).
//!
//! Gmail has them as labels, so new mail and every change bring them along, and
//! [`LabelMap`](super::filing::LabelMap) files the mail in a hidden folder for
//! each. The mail that was here before the app knew of them has none yet. So
//! each category of the Inbox is listed once, which costs five units of the
//! quota for five hundred messages.

use super::*;

/// The most messages messages.list gives at once.
const PAGE_SIZE: usize = 500;

/// Files the mail here in the categories Gmail has it in, for those not listed
/// yet, with the mailbox API at `base`. A category that isn't listed to its end
/// starts again with the next check: a listing only adds mail to a category.
///
/// This comes after a check that read Gmail's history to its end. What changes
/// from then on, the next one tells of, so it is never undone here.
pub(super) async fn list_once(
    ctx: &SyncCtx,
    account_id: i64,
    api: &GmailApi,
    base: &str,
    send_rx: &mut mpsc::Receiver<()>,
) -> Result<()> {
    let waiting = ctx
        .db
        .read(move |conn| repo::gmail::categories_to_list(conn, account_id))
        .await?;
    let mut filed = false;
    let mut result = Ok(());
    for (label, folder_id) in waiting {
        match list(ctx, account_id, api, base, send_rx, label, folder_id).await {
            Ok(Listed::Filed(any)) => filed |= any,
            Ok(Listed::Later) => break,
            // Gmail turned the request down. That stops no other category, and
            // never a check.
            Err(error @ (CoreError::Other(_) | CoreError::NotFound(_))) => {
                tracing::warn!(account_id, %error, "a Gmail category could not be listed");
            }
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if filed {
        // No row changed, only the lists it is in.
        ctx.bus.emit(CoreEvent::MailUpdated {
            thread_ids: Vec::new(),
        });
    }
    result
}

/// How the listing of a category went.
enum Listed {
    /// It is through, and whether any mail was filed.
    Filed(bool),
    /// It waits for another check.
    Later,
}

async fn list(
    ctx: &SyncCtx,
    account_id: i64,
    api: &GmailApi,
    base: &str,
    send_rx: &mut mpsc::Receiver<()>,
    label: String,
    folder_id: i64,
) -> Result<Listed> {
    let pace = ctx.pace.account(account_id);
    let room_at = || pace.room_at(cost::MESSAGES_LIST, cost::BACKGROUND_MINUTE);
    // A check that spent the minute's quota has other mail to bring first.
    if room_at() > tokio::time::Instant::now() {
        return Ok(Listed::Later);
    }
    let mut any = false;
    let mut token: Option<String> = None;
    loop {
        // Large downloads wait on a metered connection (#253).
        if ctx.metered.downloads_wait() {
            return Ok(Listed::Later);
        }
        tokio::time::sleep_until(room_at()).await;
        // What the user does here goes out meanwhile.
        execute_actions(api, send_rx).await?;
        let mut url = format!(
            "{base}/messages?labelIds=INBOX&labelIds={}&maxResults={PAGE_SIZE}\
             &fields=messages/id,nextPageToken",
            urlencode(&label)
        );
        if let Some(token) = &token {
            url.push_str("&pageToken=");
            url.push_str(&urlencode(token));
        }
        let page = api.get_json(&url, cost::MESSAGES_LIST).await?;
        let ids = page["messages"].as_array().into_iter().flatten();
        let ids = ids.filter_map(|message| message["id"].as_str().map(str::to_owned));
        let ids = ids.collect::<Vec<_>>();
        let next = gmail_page_token(&page)?;
        if next.is_some() && next == token {
            return Err(CoreError::Network(
                "Gmail category pagination cursor did not advance".into(),
            ));
        }
        let through = next.is_none().then(|| label.clone());
        any |= ctx
            .db
            .write(move |conn| {
                let tx = conn.transaction()?;
                let filed = repo::gmail::file_in_category(&tx, account_id, folder_id, &ids)?;
                if let Some(label) = through {
                    repo::gmail::category_listed(&tx, account_id, &label)?;
                }
                tx.commit()?;
                Ok(filed)
            })
            .await?;
        if next.is_none() {
            return Ok(Listed::Filed(any));
        }
        token = next;
    }
}

#[cfg(test)]
mod tests {
    use super::super::stand_in::Account;
    use super::*;
    use crate::models::{ActionKind, ActionParams, GmailCategory};

    /// Mail that was here before the app knew of the categories.
    async fn updated(mail: &[(&str, &str, &[&str])]) -> Account {
        let account = Account::with(mail).await;
        account.knows_categories().await;
        account
    }

    async fn list_now(account: &Account) -> Result<()> {
        let (_send_tx, mut send_rx) = mpsc::channel(1);
        list_once(&account.ctx, 1, &account.api, &account.base, &mut send_rx).await
    }

    /// The mail that each of Gmail's categories with a folder has here, with
    /// what is archived.
    async fn filed(account: &Account) -> Vec<String> {
        account
            .read(|conn| {
                Ok(conn
                    .prepare(
                        "SELECT f.role || ' ' || m.gm_msgid FROM message_folders mf
                         JOIN folders f ON f.id = mf.folder_id
                         JOIN messages m ON m.id = mf.message_id
                         WHERE f.role LIKE 'gmail~_%' ESCAPE '~' ORDER BY 1",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    const MAIL: [(&str, &str, &[&str]); 5] = [
        ("m1", "c1", &["INBOX", "CATEGORY_SOCIAL"]),
        ("m2", "c2", &["INBOX", "CATEGORY_PROMOTIONS"]),
        ("m3", "c3", &["INBOX", "CATEGORY_PROMOTIONS"]),
        ("m4", "c4", &["INBOX", "CATEGORY_PERSONAL"]),
        ("m5", "c5", &["CATEGORY_SOCIAL"]),
    ];

    #[tokio::test]
    async fn mail_from_before_is_listed_once_and_later_changes_follow() {
        let account = updated(&MAIL).await;
        assert!(filed(&account).await.is_empty());
        list_now(&account).await.unwrap();
        assert_eq!(
            account.calls(),
            [
                "list INBOX and CATEGORY_FORUMS",
                "list INBOX and CATEGORY_PROMOTIONS",
                "list INBOX and CATEGORY_SOCIAL",
                "list INBOX and CATEGORY_UPDATES",
            ]
        );
        assert_eq!(
            filed(&account).await,
            [
                "gmail_promotions m2",
                "gmail_promotions m3",
                "gmail_social m1"
            ]
        );
        // The labels are listed with every check, the mail isn't.
        account.knows_categories().await;
        list_now(&account).await.unwrap();
        assert!(account.calls().is_empty());

        // New mail, mail moved to another category on Gmail and mail that is
        // back in the Inbox.
        {
            let mut gmail = account.gmail.lock().unwrap();
            gmail.receive("m6", "c6", &["INBOX", "CATEGORY_UPDATES"]);
            gmail.change("m2", &["CATEGORY_FORUMS"], &["CATEGORY_PROMOTIONS"]);
            gmail.change("m5", &["INBOX"], &[]);
        }
        account.check().await;
        assert_eq!(
            filed(&account).await,
            [
                "gmail_forums m2",
                "gmail_promotions m3",
                "gmail_social m1",
                "gmail_social m5",
                "gmail_updates m6"
            ]
        );
        account.assert_filed_as_on_gmail().await;
    }

    /// What was listed before a break isn't asked for again, but for the
    /// category it was in.
    #[tokio::test]
    async fn a_listing_goes_on_after_a_break() {
        let account = updated(&MAIL).await;
        {
            let mut gmail = account.gmail.lock().unwrap();
            gmail.list_page = Some(1);
            gmail.quota = Some(2);
        }
        let error = list_now(&account).await.unwrap_err();
        assert!(matches!(error, CoreError::RateLimited { .. }), "{error}");
        assert_eq!(filed(&account).await, ["gmail_promotions m3"]);
        account.calls();
        account.gmail.lock().unwrap().quota = None;
        list_now(&account).await.unwrap();
        assert_eq!(
            account.calls(),
            [
                "list INBOX and CATEGORY_PROMOTIONS",
                "list INBOX and CATEGORY_PROMOTIONS",
                "list INBOX and CATEGORY_SOCIAL",
                "list INBOX and CATEGORY_UPDATES",
            ]
        );
        assert_eq!(filed(&account).await.len(), 3);
    }

    #[tokio::test]
    async fn a_listing_waits_on_a_metered_connection_and_for_the_quota() {
        let account = updated(&MAIL).await;
        account.ctx.metered.set_probe(std::sync::Arc::new(|| true));
        account.ctx.metered.set_pause(true);
        list_now(&account).await.unwrap();
        account.ctx.metered.set_pause(false);
        account.api.spend(cost::BACKGROUND_MINUTE);
        list_now(&account).await.unwrap();
        assert!(account.calls().is_empty());
        assert!(filed(&account).await.is_empty());
    }

    /// The folders of the categories are nowhere a folder can be chosen, and
    /// the mail in them goes where the user sends it with its category.
    #[tokio::test]
    async fn the_categories_stay_with_mail_that_moves_and_no_list_has_their_folders() {
        let account = updated(&MAIL).await;
        list_now(&account).await.unwrap();
        account.calls();
        let folders = account
            .read(|conn| repo::folders::list_info(conn, Some(1)))
            .await;
        assert!(!folders.is_empty());
        for folder in &folders {
            assert!(!folder.path.contains("CATEGORY"), "{}", folder.path);
        }
        for category in GmailCategory::ALL
            .into_iter()
            .filter_map(GmailCategory::role)
        {
            let folder = account
                .read(move |conn| repo::folders::by_role(conn, 1, category))
                .await;
            assert!(folder.is_some(), "{category}");
        }

        let work = ActionParams {
            target_folder_id: Some(account.folder("Work").await),
            ..Default::default()
        };
        let before = account.filed().await;
        for (kind, params, on_gmail) in [
            (ActionKind::Archive, None, "modify conversation c1 -INBOX"),
            (ActionKind::Trash, None, "trash conversation c1"),
            (
                ActionKind::Move,
                Some(work),
                "modify conversation c1 +Label_1 -INBOX",
            ),
        ] {
            let actions = account.act(kind, &["c1"], params).await;
            assert_eq!(account.go_out().await, [on_gmail]);
            assert!(filed(&account).await.contains(&"gmail_social m1".into()));
            assert!(account.labels("m1").contains(&"CATEGORY_SOCIAL".into()));
            account.undo(actions).await;
            account.go_out().await;
            assert_eq!(account.filed().await, before, "{kind:?}");
        }
    }

    /// Mail can't come back into a category from a check that knows less than
    /// Gmail's history: a folder made anew has none of its mail.
    #[tokio::test]
    async fn a_category_whose_folder_is_new_is_listed_again() {
        let account = updated(&MAIL).await;
        list_now(&account).await.unwrap();
        account.calls();
        account
            .write(|conn| {
                conn.execute("DELETE FROM folders WHERE role = 'gmail_social'", [])?;
                Ok(())
            })
            .await;
        account.knows_categories().await;
        list_now(&account).await.unwrap();
        assert_eq!(account.calls(), ["list INBOX and CATEGORY_SOCIAL"]);
        assert!(filed(&account).await.contains(&"gmail_social m1".into()));
    }
}
