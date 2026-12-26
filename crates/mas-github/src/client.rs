//! The few requests to GitHub that the bridge needs: all to its REST API but one.
//!
//! No request is repeated here. After one that changes something and has no usable answer, nobody
//! knows whether it took effect, so the next pass looks what there is before it writes again.
//!
//! What was read is asked for again with the tag that GitHub gave it. If nothing has changed,
//! GitHub says just that, and does not count the request towards its limit. It does count what it
//! refuses, so that is not asked for again in each pass.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use mas_vocab::one_line;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, DATE, ETAG,
    IF_NONE_MATCH, LINK, LOCATION, RETRY_AFTER,
};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::same;
use crate::{BridgeError, Token};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
/// What GitHub asks for if it says that there is a limit, but not when it ends.
const UNKNOWN_WAIT: Duration = Duration::from_secs(60);
/// The limits of GitHub start anew each hour. A wrong clock or header must not stop the bridge
/// for longer.
const LONGEST_WAIT: Duration = Duration::from_secs(65 * 60);
/// Of 100 entries each. GitHub allows fewer comments on an issue.
const MAX_PAGES: usize = 100;
/// How long GitHub is taken at its word that it refuses something.
const HOLD: Duration = Duration::from_secs(10 * 60);
/// Has an answer say in `body_html` what GitHub shows of a text.
const SHOWN: &str = "application/vnd.github.full+json";
/// Who has changed the texts of issues and comments last, and when. Only GitHub's GraphQL API says
/// that.
pub(crate) const EDITS: &str = "query($ids: [ID!]!) { nodes(ids: $ids) { \
    ... on Comment { lastEditedAt editor { __typename login } } } }";
/// Most texts that GitHub can be asked about at once.
const MAX_IDS: usize = 100;
/// So many answers in a row may be missing before the rest of a repository is left for the next
/// pass. Each takes [`TIMEOUT`], and the other repositories wait.
const MAX_LOST: u32 = 3;

/// Why a request to GitHub came to nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GithubError {
    /// Too many requests. None may be sent before this time has passed.
    #[error("GitHub asks to wait for {} seconds before the next request", wait.as_secs())]
    Limited {
        /// How long.
        wait: Duration,
    },
    /// The token is not, or not any more, good for anything.
    #[error("GitHub does not accept the token")]
    Unauthorized,
    /// There is nothing by that name, or the token may not see it: GitHub does not say which.
    #[error("GitHub says that there is no such thing, or that the token may not see it")]
    NotFound,
    /// It was there and has been deleted.
    #[error("GitHub says that it was deleted")]
    Deleted,
    /// It is somewhere else now, at the address given.
    #[error("GitHub says that it has moved")]
    Moved(String),
    /// GitHub will not do that.
    #[error("GitHub refuses, status {status}: {message}")]
    Refused {
        /// Of HTTP.
        status: u16,
        /// In the words of GitHub.
        message: String,
    },
    /// Something is wrong on GitHub's side, or its answer is missing or makes no sense. A change
    /// may have been made.
    #[error("GitHub failed: {0}")]
    Failed(String),
    /// There is no connection. Nothing was changed.
    #[error("GitHub cannot be reached: {0}")]
    Unreachable(String),
}

impl GithubError {
    /// Whether the next request would fail as well.
    pub(crate) fn is_general(&self) -> bool {
        matches!(
            self,
            GithubError::Limited { .. } | GithubError::Unauthorized | GithubError::Unreachable(_)
        )
    }

    /// Whether it says that an issue is not there any more, or that it cannot be found.
    pub(crate) fn is_gone(&self) -> bool {
        matches!(
            self,
            GithubError::NotFound | GithubError::Deleted | GithubError::Moved(_)
        )
    }

    /// Whether GitHub refuses this because the token is that of an App. It says so in words only.
    pub(crate) fn is_about_an_app(&self) -> bool {
        matches!(self, GithubError::Refused { message, .. } if message.contains("integration"))
    }
}

type Result<T, E = GithubError> = std::result::Result<T, E>;

/// An account.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct User {
    pub login: String,
    /// `User`, `Organization` or `Bot`.
    #[serde(rename = "type", default)]
    kind: String,
}

impl User {
    pub fn is_bot(&self) -> bool {
        self.kind == "Bot"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Label {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Repo {
    /// Its present name.
    pub full_name: String,
    #[serde(default = "yes")]
    pub has_issues: bool,
    /// Nothing in it can be changed then.
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    pub private: bool,
    /// What the account of the token may do. For an App it means nothing.
    pub permissions: Option<Permissions>,
}

impl Repo {
    /// Why no ticket can come from there.
    pub fn trouble(&self) -> Option<&'static str> {
        if !self.has_issues {
            Some("issues are turned off in the settings of this repository")
        } else if self.archived {
            Some("this repository is archived, so nothing can be changed there")
        } else {
            None
        }
    }
}

/// What a role allows, whatever its name is.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Permissions {
    triage: bool,
    push: bool,
    maintain: bool,
    admin: bool,
}

impl Permissions {
    pub fn may_label(&self) -> bool {
        self.triage || self.push || self.maintain || self.admin
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Issue {
    /// Its name in GitHub's GraphQL API.
    pub node_id: String,
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    /// See [`Github::shown_issue`].
    pub body_html: Option<String>,
    state: String,
    labels: Vec<Label>,
    /// Missing if the account was deleted.
    pub user: Option<User>,
    pub html_url: String,
    /// GitHub lists pull requests among the issues.
    pull_request: Option<IgnoredAny>,
}

impl Issue {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    pub fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| same(&l.name, label))
    }
}

/// Something that somebody did to an issue. Later ones have higher ids.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Event {
    pub id: u64,
    /// `labeled`, `closed`, `renamed` and so on.
    pub event: String,
    pub actor: Option<User>,
    label: Option<Label>,
    pub created_at: DateTime<Utc>,
}

impl Event {
    /// Whether it is `what`, done with this label.
    pub fn is(&self, what: &str, label: &str) -> bool {
        self.event == what && self.label.as_ref().is_some_and(|l| same(&l.name, label))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Comment {
    pub id: u64,
    pub node_id: String,
    pub body: Option<String>,
    /// See [`Github::shown_comments`].
    pub body_html: Option<String>,
    pub user: Option<User>,
    pub created_at: DateTime<Utc>,
}

/// The last change to the text of an issue or comment, if there was one.
#[derive(Debug, Deserialize)]
pub(crate) struct Edit {
    // Without these lines, an answer that does not say it would mean that there was none.
    #[serde(rename = "lastEditedAt", deserialize_with = "Option::deserialize")]
    pub at: Option<DateTime<Utc>>,
    #[serde(deserialize_with = "Option::deserialize")]
    editor: Option<Editor>,
}

#[derive(Debug, Deserialize)]
struct Editor {
    #[serde(rename = "__typename")]
    kind: String,
    login: String,
}

impl Edit {
    /// Under the name that the REST API has for the account. `None` if that was deleted.
    pub fn by(&self) -> Option<String> {
        let Editor { kind, login } = self.editor.as_ref()?;
        Some(match kind == "Bot" {
            true => format!("{login}[bot]"),
            false => login.clone(),
        })
    }
}

#[derive(Deserialize)]
struct Permission {
    permission: String,
    role_name: Option<String>,
    user: Option<Member>,
}

#[derive(Deserialize)]
struct Member {
    permissions: Option<Permissions>,
}

impl Permission {
    fn may_label(&self) -> bool {
        // `permission` knows no `triage` and calls it `read`. An organisation can give its own
        // names to roles; then only the single permissions tell.
        let role = self.role_name.as_deref().unwrap_or_default();
        let member = self.user.as_ref().and_then(|u| u.permissions.as_ref());
        ["admin", "write"].contains(&self.permission.as_str())
            || ["triage", "maintain"].contains(&role)
            || member.is_some_and(Permissions::may_label)
    }
}

/// An answer with a body.
#[derive(Debug, Clone)]
struct Page {
    body: String,
    next: Option<Url>,
}

struct Known {
    tag: HeaderValue,
    page: Page,
    /// Whether this pass has asked for it.
    used: bool,
}

/// GitHub, as seen by the account that the token belongs to.
pub(crate) struct Github {
    http: reqwest::Client,
    api: Url,
    graphql: Url,
    token: Token,
    known: Mutex<HashMap<Url, Known>>,
    /// What GitHub has refused, and until when it is not asked for that again.
    held: Mutex<HashMap<String, (Instant, GithubError)>>,
    /// Who may set labels, by the address that tells it, as far as this pass has asked.
    members: Mutex<HashMap<Url, bool>>,
    /// How many answers in a row were missing.
    lost: AtomicU32,
    /// Whether the answer to a change was missing in this pass.
    is_unsure: AtomicBool,
    /// What the token is good for, if GitHub has said so.
    scopes: OnceLock<String>,
}

impl Github {
    pub fn new(api: &str, token: Token) -> Result<Self, BridgeError> {
        let bad = |why: &str| BridgeError::Config(format!("the address of GitHub's API {why}"));
        // The address is not repeated, as it can have a password.
        let api = Url::parse(api).map_err(|e| bad(&format!("is malformed: {e}")))?;
        let host = api.host_str().unwrap_or_default();
        let host = host.trim_matches(['[', ']']);
        let ip = host.parse::<IpAddr>();
        let is_here = host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback());
        if api.scheme() != "https" && !(api.scheme() == "http" && is_here) {
            return Err(bad("must begin with https://, as the token is sent there"));
        }
        if !api.username().is_empty()
            || api.password().is_some()
            || api.query().is_some()
            || api.fragment().is_some()
        {
            return Err(bad("must have neither credentials nor query nor fragment"));
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.reveal()))
            .map_err(|_| BridgeError::Config("the token cannot be sent".into()))?;
        bearer.set_sensitive(true);
        let version = HeaderName::from_static("x-github-api-version");
        let headers = HeaderMap::from_iter([
            (AUTHORIZATION, bearer),
            (
                ACCEPT,
                HeaderValue::from_static("application/vnd.github+json"),
            ),
            (version, HeaderValue::from_static("2022-11-28")),
        ]);
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent("mas-github")
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TIMEOUT)
            // It would take the token along.
            .redirect(reqwest::redirect::Policy::none());
        if is_here {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| BridgeError::Config(format!("cannot set up HTTP: {}", e.without_url())))?;
        // On a server of one's own, both APIs are below /api.
        let mut graphql = api.clone();
        if let Ok(mut path) = graphql.path_segments_mut() {
            path.pop_if_empty();
            if api.path().trim_end_matches('/').ends_with("/v3") {
                path.pop();
            }
            path.push("graphql");
        }
        Ok(Github {
            http,
            api,
            graphql,
            token,
            known: Mutex::default(),
            held: Mutex::default(),
            members: Mutex::default(),
            lost: AtomicU32::new(0),
            is_unsure: AtomicBool::new(false),
            scopes: OnceLock::new(),
        })
    }

    /// Forgets what the last pass had no use for.
    pub fn next_pass(&self) {
        lock(&self.known).retain(|_, k| std::mem::replace(&mut k.used, false));
        let now = Instant::now();
        lock(&self.held).retain(|_, (until, _)| *until > now);
        lock(&self.members).clear();
        self.is_unsure.store(false, Ordering::Relaxed);
        self.next_repository();
    }

    /// Forgets that answers were missing. That can be so in one repository only, if it is very
    /// large for example.
    pub fn next_repository(&self) {
        self.lost.store(0, Ordering::Relaxed);
    }

    /// Whether so many answers were missing that nothing more is asked for until the next
    /// repository.
    pub fn is_silent(&self) -> bool {
        self.lost.load(Ordering::Relaxed) >= MAX_LOST
    }

    /// Whether this pass has changed something, or perhaps not: there was no good answer.
    pub fn is_unsure(&self) -> bool {
        self.is_unsure.load(Ordering::Relaxed)
    }

    /// Does not ask again for a while if GitHub refuses it.
    async fn held<T>(
        &self,
        what: String,
        is_refusal: impl Fn(&GithubError) -> bool,
        ask: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let known = lock(&self.held).get(&what).cloned();
        if let Some((_, error)) = known.filter(|(until, _)| *until > Instant::now()) {
            return Err(error);
        }
        let answer = ask.await;
        if let Err(e) = &answer {
            if is_refusal(e) {
                lock(&self.held).insert(what, (Instant::now() + HOLD, e.clone()));
            }
        }
        answer
    }

    // --- what the bridge asks for ---

    /// Whose token it is. GitHub refuses this to Apps.
    pub async fn account(&self) -> Result<User> {
        self.read(self.url(&["user"])).await
    }

    /// Any account. The name of an App's has `[bot]` at its end.
    pub async fn user(&self, login: &str) -> Result<User> {
        self.read(self.url(&["users", login])).await
    }

    /// What the token is good for, if it is of the sort for which GitHub says so.
    pub fn scopes(&self) -> Option<&str> {
        self.scopes.get().map(String::as_str)
    }

    /// The repository, also if it has another name by now.
    pub async fn repository(&self, name: &str) -> Result<Repo> {
        match self.read(self.within(name, &[])).await {
            Err(GithubError::Moved(to)) => match self.api.join(&to) {
                Ok(to) if self.is_same_host(&to) => self.read(to).await,
                _ => Err(GithubError::Moved(to)),
            },
            answer => answer,
        }
    }

    /// The open issues that have the label.
    pub async fn labelled(&self, repo: &str, label: &str) -> Result<Vec<Issue>> {
        let query = [("state", "open"), ("labels", label)];
        self.issues(repo, &query).await
    }

    /// All issues that have changed since.
    pub async fn issues_since(&self, repo: &str, since: DateTime<Utc>) -> Result<Vec<Issue>> {
        let since = since.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let query = [("state", "all"), ("since", since.as_str())];
        self.issues(repo, &query).await
    }

    async fn issues(&self, repo: &str, query: &[(&str, &str)]) -> Result<Vec<Issue>> {
        let mut url = self.within(repo, &["issues"]);
        // The oldest first, so that new ones do not shift the others from page to page.
        url.query_pairs_mut()
            .extend_pairs(query)
            .extend_pairs([("sort", "created"), ("direction", "asc")]);
        let mut issues: Vec<Issue> = self.list(url).await?;
        issues.retain(|i| i.pull_request.is_none());
        Ok(issues)
    }

    pub async fn issue(&self, repo: &str, number: u64) -> Result<Issue> {
        let url = self.within(repo, &["issues", &number.to_string()]);
        self.read(url).await
    }

    /// The same with `body_html`.
    pub async fn shown_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        let url = self.within(repo, &["issues", &number.to_string()]);
        parse(&self.page(url, true).await?.body)
    }

    /// The comments with `body_html`.
    pub async fn shown_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let url = self.within(repo, &["issues", &number.to_string(), "comments"]);
        self.pages(url, true).await
    }

    /// The last changes to the texts of issues and comments, in the order of their `node_id`s.
    pub async fn edits(&self, ids: &[&str]) -> Result<Vec<Edit>> {
        let mut edits = Vec::new();
        let mut rest = ids;
        loop {
            let (part, more) = rest.split_at(rest.len().min(MAX_IDS));
            let query = json!({"query": EDITS, "variables": {"ids": part}}).to_string();
            let is_refusal =
                |e: &GithubError| matches!(e, GithubError::Refused { .. } | GithubError::NotFound);
            let found = self.held(query.clone(), is_refusal, self.ask(query));
            let found = found.await?;
            if found.len() != part.len() {
                return Err(failed("it has not said of each text who changed it"));
            }
            edits.extend(found);
            if more.is_empty() {
                return Ok(edits);
            }
            rest = more;
        }
    }

    /// Asks the GraphQL API, which has its own way to say that something is wrong.
    async fn ask(&self, query: String) -> Result<Vec<Edit>> {
        #[derive(Deserialize)]
        struct Answer {
            data: Data,
        }
        #[derive(Deserialize)]
        struct Data {
            nodes: Vec<Edit>,
        }
        let request = self.http.post(self.graphql.clone()).body(query);
        let answer = self.send(request.header(CONTENT_TYPE, "application/json"));
        let answer = answer.await?;
        let headers = answer.headers().clone();
        let text = self.text(answer).await?;
        let error = &parse::<Value>(&text)?["errors"][0];
        match error.is_null() {
            true => Ok(parse::<Answer>(&text)?.data.nodes),
            false => Err(graphql_error(
                error["type"].as_str(),
                &headers,
                self.message(&text),
            )),
        }
    }

    /// What was done to an issue, the oldest first.
    pub async fn events(&self, repo: &str, number: u64) -> Result<Vec<Event>> {
        let number = number.to_string();
        self.list(self.within(repo, &["issues", &number, "events"]))
            .await
    }

    /// The comments on an issue, the oldest first.
    pub async fn comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let number = number.to_string();
        self.list(self.within(repo, &["issues", &number, "comments"]))
            .await
    }

    /// The same for an issue whose ticket is over. If it is gone, it is not asked for again for a
    /// while.
    pub async fn comments_of_old(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        let what = format!("comments {repo}#{number}");
        let ask = self.comments(repo, number);
        self.held(what, GithubError::is_gone, ask).await
    }

    /// The newest issue, if there is any.
    pub async fn newest_issue(&self, repo: &str) -> Result<Option<Issue>> {
        let mut url = self.within(repo, &["issues"]);
        url.query_pairs_mut().append_pair("per_page", "1");
        let newest: Vec<Issue> = self.read(url).await?;
        Ok(newest.into_iter().next())
    }

    /// Whether the repository has the label, so that somebody can set it.
    pub async fn has_label(&self, repo: &str, label: &str) -> Result<bool> {
        match self
            .page(self.within(repo, &["labels", label]), false)
            .await
        {
            Ok(_) => Ok(true),
            Err(GithubError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether somebody has at least the permission `triage`, and so may set labels.
    pub async fn may_label(&self, repo: &str, login: &str) -> Result<bool> {
        let url = self.within(repo, &["collaborators", login, "permission"]);
        let known = lock(&self.members).get(&url).copied();
        if let Some(may) = known {
            return Ok(may);
        }
        // GitHub finds nothing here for Apps.
        let is_unknown = |e: &GithubError| *e == GithubError::NotFound;
        let ask = self.read::<Permission>(url.clone());
        let may = match self.held(url.to_string(), is_unknown, ask).await {
            Ok(p) => p.may_label(),
            Err(GithubError::NotFound) => false,
            Err(e) => return Err(e),
        };
        lock(&self.members).insert(url, may);
        Ok(may)
    }

    pub async fn create_issue(&self, repo: &str, title: &str, body: &str) -> Result<Issue> {
        let url = self.within(repo, &["issues"]);
        let request = json!({"title": title, "body": body});
        self.create(url, request).await
    }

    pub async fn close_issue(&self, repo: &str, number: u64, reason: &str) -> Result<()> {
        let url = self.within(repo, &["issues", &number.to_string()]);
        let request = json!({"state": "closed", "state_reason": reason});
        self.write(Method::PATCH, url, Some(request))
            .await
            .map(drop)
    }

    pub async fn create_comment(&self, repo: &str, number: u64, body: &str) -> Result<Comment> {
        let url = self.within(repo, &["issues", &number.to_string(), "comments"]);
        self.create(url, json!({"body": body})).await
    }

    pub async fn edit_comment(&self, repo: &str, id: u64, body: &str) -> Result<()> {
        let url = self.within(repo, &["issues", "comments", &id.to_string()]);
        let request = json!({"body": body});
        self.write(Method::PATCH, url, Some(request))
            .await
            .map(drop)
    }

    pub async fn delete_comment(&self, repo: &str, id: u64) -> Result<()> {
        let url = self.within(repo, &["issues", "comments", &id.to_string()]);
        match self.write(Method::DELETE, url, None).await {
            // Somebody was faster.
            Ok(_) | Err(GithubError::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    // --- how it does ---

    fn url(&self, path: &[&str]) -> Url {
        let mut url = self.api.clone();
        // Only addresses that cannot have a path fail here, and this one has a host.
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        url
    }

    /// An address below that of a repository, given by its full name.
    fn within(&self, repo: &str, path: &[&str]) -> Url {
        let repo = repo.split('/');
        let path: Vec<&str> = ["repos"]
            .into_iter()
            .chain(repo)
            .chain(path.iter().copied())
            .collect();
        self.url(&path)
    }

    fn is_same_host(&self, url: &Url) -> bool {
        url.origin() == self.api.origin()
    }

    async fn read<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        parse(&self.page(url, false).await?.body)
    }

    async fn list<T: DeserializeOwned>(&self, url: Url) -> Result<Vec<T>> {
        self.pages(url, false).await
    }

    /// All pages of a list.
    async fn pages<T: DeserializeOwned>(&self, mut url: Url, shown: bool) -> Result<Vec<T>> {
        url.query_pairs_mut().append_pair("per_page", "100");
        let mut all = Vec::new();
        for _ in 0..MAX_PAGES {
            let page = self.page(url, shown).await?;
            all.extend(parse::<Vec<T>>(&page.body)?);
            match page.next {
                None => return Ok(all),
                Some(next) if self.is_same_host(&next) => url = next,
                Some(_) => return Err(failed("the next page of a list is on another host")),
            }
        }
        // Half a list could be taken for a whole one.
        Err(failed("a list does not end"))
    }

    /// One page. With `shown`, texts are there as GitHub shows them, too. That is asked for only
    /// when a ticket is about to start, so it is not kept.
    async fn page(&self, url: Url, shown: bool) -> Result<Page> {
        let mut request = self.http.get(url.clone());
        if shown {
            let answer = self.send(request.header(ACCEPT, SHOWN)).await?;
            let next = answer.headers().get(LINK).and_then(next_page);
            let body = self.text(answer).await?;
            return Ok(Page { body, next });
        }
        let tag = lock(&self.known).get(&url).map(|k| k.tag.clone());
        if let Some(tag) = tag {
            request = request.header(IF_NONE_MATCH, tag);
        }
        let answer = self.send(request).await?;
        if answer.status() == StatusCode::NOT_MODIFIED {
            let mut known = lock(&self.known);
            let known = known.get_mut(&url);
            let known = known.ok_or_else(|| failed("not modified, but never asked for"))?;
            known.used = true;
            return Ok(known.page.clone());
        }
        let next = answer.headers().get(LINK).and_then(next_page);
        let tag = answer.headers().get(ETAG).cloned();
        let body = self.text(answer).await?;
        let page = Page { body, next };
        let mut known = lock(&self.known);
        match tag {
            Some(tag) => {
                let page = page.clone();
                let used = true;
                known.insert(url, Known { tag, page, used });
            }
            None => drop(known.remove(&url)),
        }
        Ok(page)
    }

    async fn create<T: DeserializeOwned>(&self, url: Url, body: Value) -> Result<T> {
        let answer = self.write(Method::POST, url, Some(body)).await?;
        self.sure(parse(&answer))
    }

    async fn write(&self, method: Method, url: Url, body: Option<Value>) -> Result<String> {
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        // If GitHub does not take one text, it can still take another.
        let what = format!("{method} {url} {body}");
        let is_refusal = |e: &GithubError| matches!(e, GithubError::Refused { .. });
        let mut request = self.http.request(method, url);
        if !body.is_empty() {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        let ask = async { self.text(self.send(request).await?).await };
        self.sure(self.held(what, is_refusal, ask).await)
    }

    /// Notes if nobody can know from the answer whether a change was made.
    fn sure<T>(&self, answer: Result<T>) -> Result<T> {
        if matches!(answer, Err(GithubError::Failed(_))) {
            self.is_unsure.store(true, Ordering::Relaxed);
        }
        answer
    }

    async fn text(&self, answer: Response) -> Result<String> {
        let text = answer.text().await.map_err(|e| self.missing(e))?;
        self.next_repository();
        Ok(text)
    }

    /// What it means that there is no answer.
    fn missing(&self, e: reqwest::Error) -> GithubError {
        let is_general = e.is_connect();
        let why = with_causes(e);
        if is_general {
            return GithubError::Unreachable(why);
        }
        self.lost.fetch_add(1, Ordering::Relaxed);
        GithubError::Failed(format!("there is no answer: {why}"))
    }

    /// Sends a request once and tells what an answer without success means.
    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        if self.is_silent() {
            return Err(failed(
                "too many answers were missing. The next pass goes on",
            ));
        }
        let answer = request.send().await.map_err(|e| self.missing(e))?;
        let scopes = answer.headers().get("x-oauth-scopes");
        if let Some(scopes) = scopes.and_then(|s| s.to_str().ok()) {
            // An empty list says nothing: tokens of the newer sort have no scopes.
            if !scopes.trim().is_empty() {
                let _ = self.scopes.set(scopes.to_owned());
            }
        }
        let status = answer.status();
        if status.is_success() {
            return Ok(answer);
        }
        self.next_repository();
        if status == StatusCode::NOT_MODIFIED {
            return Ok(answer);
        }
        let headers = answer.headers().clone();
        let message = self.message(&answer.text().await.unwrap_or_default());
        Err(match status {
            StatusCode::UNAUTHORIZED => GithubError::Unauthorized,
            StatusCode::NOT_FOUND => GithubError::NotFound,
            StatusCode::GONE => GithubError::Deleted,
            StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                match limit(status, &headers, &message) {
                    Some(wait) => GithubError::Limited { wait },
                    None => refused(status, message),
                }
            }
            _ if status.is_redirection() => {
                let to = headers.get(LOCATION).and_then(|to| to.to_str().ok());
                GithubError::Moved(to.unwrap_or_default().to_owned())
            }
            _ if status.is_server_error() => GithubError::Failed(format!("status {status}")),
            _ => refused(status, message),
        })
    }

    /// What GitHub says about an error, fit for a log.
    fn message(&self, body: &str) -> String {
        let body: Value = serde_json::from_str(body).unwrap_or_default();
        let texts = [&body["message"], &body["errors"][0]["message"]];
        let texts: Vec<&str> = texts.into_iter().filter_map(Value::as_str).collect();
        let text = texts.join(": ").replace(self.token.reveal(), "...");
        one_line(&text.chars().take(300).collect::<String>())
    }
}

fn refused(status: StatusCode, message: String) -> GithubError {
    GithubError::Refused {
        status: status.as_u16(),
        message,
    }
}

/// What an error of the GraphQL API means. The status is that of success then.
fn graphql_error(kind: Option<&str>, headers: &HeaderMap, message: String) -> GithubError {
    match kind.unwrap_or_default() {
        "RATE_LIMITED" | "RATE_LIMIT" => GithubError::Limited {
            wait: limit(StatusCode::TOO_MANY_REQUESTS, headers, "").unwrap_or(UNKNOWN_WAIT),
        },
        "FORBIDDEN" | "INSUFFICIENT_SCOPES" => refused(StatusCode::FORBIDDEN, message),
        "NOT_FOUND" => GithubError::NotFound,
        _ => failed(&message),
    }
}

fn failed(why: &str) -> GithubError {
    GithubError::Failed(why.into())
}

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An error with its causes, as the first one says nothing.
fn with_causes(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    text
}

fn parse<T: DeserializeOwned>(body: &str) -> Result<T> {
    serde_json::from_str(body).map_err(|e| failed(&format!("its answer cannot be read: {e}")))
}

/// How long to wait if the answer is about a limit, as GitHub documents it.
fn limit(status: StatusCode, headers: &HeaderMap, message: &str) -> Option<Duration> {
    let number = |name: HeaderName| {
        let value = headers.get(name)?.to_str().ok()?;
        value.trim().parse::<u64>().ok()
    };
    let wait = if let Some(seconds) = number(RETRY_AFTER) {
        Duration::from_secs(seconds)
    } else if number(HeaderName::from_static("x-ratelimit-remaining")) == Some(0) {
        let reset = number(HeaderName::from_static("x-ratelimit-reset"));
        // By GitHub's clock, as this machine's may be wrong.
        let date = headers.get(DATE).and_then(|date| date.to_str().ok());
        let date = date.and_then(|date| DateTime::parse_from_rfc2822(date).ok());
        let now = date.map_or_else(|| Utc::now().timestamp(), |date| date.timestamp());
        let now = u64::try_from(now).unwrap_or_default();
        // The second in which it ends is not over yet.
        reset.map_or(UNKNOWN_WAIT, |reset| {
            Duration::from_secs(reset.saturating_sub(now).saturating_add(1))
        })
    } else if status == StatusCode::TOO_MANY_REQUESTS
        || message.to_lowercase().contains("rate limit")
    {
        UNKNOWN_WAIT
    } else {
        return None;
    };
    Some(wait.min(LONGEST_WAIT))
}

/// The address that a `Link` header gives for `rel="next"`.
fn next_page(link: &HeaderValue) -> Option<Url> {
    link.to_str().ok()?.split(',').find_map(|link| {
        let (address, rest) = link.trim().strip_prefix('<')?.split_once('>')?;
        let mut rest = rest.split(';').map(str::trim);
        let is_next = rest.any(|p| p == "rel=\"next\"" || p == "rel=next");
        is_next.then(|| Url::parse(address).ok()).flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(list: &[(&'static str, &str)]) -> HeaderMap {
        let header = |(name, value): &(&'static str, &str)| {
            let value = HeaderValue::from_str(value).unwrap();
            (HeaderName::from_static(name), value)
        };
        list.iter().map(header).collect()
    }

    #[test]
    fn limits_are_told_from_refusals() {
        let (no, many) = (StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS);
        let date = ("date", "Wed, 21 Oct 2015 07:28:00 GMT");
        let none_left = ("x-ratelimit-remaining", "0");
        let seconds = |s| Some(Duration::from_secs(s));
        for (status, given, message, wait) in [
            (no, vec![("retry-after", "7"), none_left], "", seconds(7)),
            (
                many,
                vec![date, none_left, ("x-ratelimit-reset", "1445412490")],
                "",
                seconds(11),
            ),
            // Over already, broken, or absurd.
            (
                no,
                vec![date, none_left, ("x-ratelimit-reset", "5")],
                "",
                seconds(1),
            ),
            (
                no,
                vec![none_left, ("x-ratelimit-reset", "soon")],
                "",
                Some(UNKNOWN_WAIT),
            ),
            (
                no,
                vec![("retry-after", "99999999999")],
                "",
                Some(LONGEST_WAIT),
            ),
            (
                no,
                vec![],
                "You have exceeded a secondary rate limit.",
                Some(UNKNOWN_WAIT),
            ),
            (many, vec![], "", Some(UNKNOWN_WAIT)),
            (
                no,
                vec![("x-ratelimit-remaining", "12"), date],
                "Resource not accessible by personal access token",
                None,
            ),
        ] {
            assert_eq!(limit(status, &headers(&given), message), wait, "{given:?}");
        }
    }

    #[test]
    fn errors_of_the_graphql_api_mean_the_same_as_others() {
        let none_left = [
            ("x-ratelimit-remaining", "0"),
            ("date", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ("x-ratelimit-reset", "1445412490"),
        ];
        let error = |kind, given: &[_]| graphql_error(kind, &headers(given), "why".into());
        for (given, seconds) in [(&none_left[..], 11), (&[], 60)] {
            let wait = Duration::from_secs(seconds);
            let limited = error(Some("RATE_LIMITED"), given);
            assert_eq!(limited, GithubError::Limited { wait });
        }
        let refused = error(Some("FORBIDDEN"), &[]);
        assert!(matches!(refused, GithubError::Refused { status: 403, .. }));
        for other in [Some("SOMETHING"), None] {
            assert_eq!(error(other, &[]), GithubError::Failed("why".into()));
        }
    }

    /// Otherwise a text that a stranger has changed would seem to be as it was.
    #[test]
    fn an_answer_that_does_not_tell_of_edits_is_none() {
        let edit = |text: &str| parse::<Edit>(text).ok().map(|e| (e.at.is_some(), e.by()));
        let known = r#"{"lastEditedAt": "2026-01-01T00:00:00Z", "editor": EDITOR}"#;
        for (editor, by) in [
            (r#"{"__typename": "User", "login": "sam"}"#, Some("sam")),
            (r#"{"__typename": "Bot", "login": "sam"}"#, Some("sam[bot]")),
            ("null", None),
        ] {
            let by = by.map(str::to_owned);
            assert_eq!(edit(&known.replace("EDITOR", editor)), Some((true, by)));
        }
        let never = r#"{"lastEditedAt": null, "editor": null}"#;
        assert_eq!(edit(never), Some((false, None)));
        for bad in [
            "{}",
            r#"{"editor": null}"#,
            r#"{"lastEditedAt": null}"#,
            "null",
        ] {
            assert_eq!(edit(bad), None, "{bad}");
        }
    }

    #[test]
    fn where_the_graphql_api_is() {
        for (api, graphql) in [
            ("https://api.github.com", "https://api.github.com/graphql"),
            (
                "https://git.example/api/v3",
                "https://git.example/api/graphql",
            ),
            (
                "https://git.example/api/v3/",
                "https://git.example/api/graphql",
            ),
            ("http://127.0.0.1:1", "http://127.0.0.1:1/graphql"),
        ] {
            let github = Github::new(api, Token::new("secret").unwrap())
                .ok()
                .unwrap();
            assert_eq!(github.graphql.as_str(), graphql);
        }
    }

    #[test]
    fn the_next_page() {
        let next = |link| next_page(&HeaderValue::from_static(link)).map(String::from);
        let both = "<https://a.example/x?page=1>; rel=\"prev\", <https://a.example/x?page=3>; rel=\"next\"";
        assert_eq!(next(both).as_deref(), Some("https://a.example/x?page=3"));
        for other in [
            "",
            "x",
            "<https://a.example/x?page=1>; rel=\"last\"",
            "<nonsense>; rel=\"next\"",
        ] {
            assert_eq!(next(other), None, "{other}");
        }
    }

    #[test]
    fn the_token_goes_to_no_other_place_unprotected() {
        let new = |api| Github::new(api, Token::new("secret\n").unwrap());
        for good in [
            "https://api.github.com",
            "https://git.example/api/v3/",
            "http://127.0.0.1:1",
            "http://[::1]:1",
            "http://localhost:1",
        ] {
            assert!(new(good).is_ok(), "{good}");
        }
        for bad in [
            "http://api.github.com",
            "http://127.0.0.1.evil.example",
            "http://localhost.evil.example",
            "https://user:secret@git.example",
            "https://git.example/?x",
            "ftp://git.example",
            "git.example",
            "",
        ] {
            let Err(e) = new(bad) else {
                panic!("{bad} was accepted");
            };
            assert!(!e.to_string().contains("secret"), "{e}");
        }
        let url = new("https://git.example/api/v3/").ok().unwrap();
        let url = url.within("acme/shop", &["collaborators", "a/../b?[bot]"]);
        assert!(url
            .as_str()
            .starts_with("https://git.example/api/v3/repos/acme/shop/collaborators/a%2F..%2Fb%3F"));
        for bad in ["", " ", "a b", "a\nb", "\u{fc}"] {
            assert!(Token::new(bad).is_err());
        }
        assert_eq!(format!("{:?}", Token::new("secret").unwrap()), "Token(..)");
    }
}
