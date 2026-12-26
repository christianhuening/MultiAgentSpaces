//! A simulated GitHub on this machine, for tests and the demo: repositories, people with
//! permissions, issues with labels, events and comments, and the part of the REST API that the
//! bridge uses, with its one question to the GraphQL API. Tests play the people, look at everything
//! and make requests fail.
//!
//! Its clock goes on by a second with every change, or by more if [`FakeGithub::wait`] says so.
//!
//! # Panics
//!
//! What plays people or looks at something panics if the repository or issue does not exist: the
//! test or demo is wrong then. Requests never do.

mod html;

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::body::{Body, Bytes};
use axum::extract::State as Shared;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Router;
use chrono::{DateTime, Duration, SubsecRound, Utc};
use reqwest::Url;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::client::EDITS;
use crate::config::same;
use crate::text::{size, MAX_BODY};
use crate::Token;

/// What the token is, for a program that gets it as text.
pub const TOKEN: &str = "simulated-token";
/// Time between two changes.
const STEP: Duration = Duration::seconds(1);

/// What somebody may do in a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Like everybody in a public repository.
    Read,
    /// Set labels, close issues.
    Triage,
    /// Push.
    Write,
    /// Nearly everything.
    Maintain,
    /// Everything.
    Admin,
}

impl Role {
    /// What it allows, one by one.
    fn permissions(self) -> Value {
        json!({
            "pull": true,
            "triage": self >= Role::Triage,
            "push": self >= Role::Write,
            "maintain": self >= Role::Maintain,
            "admin": self >= Role::Admin,
        })
    }

    /// The two names that GitHub gives it: the first knows only some of them.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Role::Read => ("read", "read"),
            Role::Triage => ("read", "triage"),
            Role::Write => ("write", "write"),
            Role::Maintain => ("write", "maintain"),
            Role::Admin => ("admin", "admin"),
        }
    }
}

/// What goes wrong with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Nothing is done, and this is the status of the answer.
    Status(u16),
    /// What was asked for is done, but the answer says that something failed.
    LostAnswer,
    /// What was asked for is done, but the connection ends in the middle of the answer.
    CutOff,
    /// Nothing is done, as there were too many requests; this many seconds have to pass.
    Limit(u64),
    /// The answer is an empty list, as if everything had gone.
    EmptyList,
}

/// An issue as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeIssue {
    /// Its number.
    pub number: u64,
    /// The title.
    pub title: String,
    /// The text as it was written.
    pub body: String,
    /// Who opened it.
    pub author: String,
    /// Its labels.
    pub labels: Vec<String>,
    /// Whether it is open.
    pub is_open: bool,
    /// Why it was closed, `completed` for example.
    pub reason: Option<String>,
    /// Those that were not deleted.
    pub comments: Vec<FakeComment>,
}

/// A comment as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeComment {
    /// Its id.
    pub id: u64,
    /// Who wrote it.
    pub author: String,
    /// The text as it was written.
    pub body: String,
    /// How often it was changed.
    pub edits: u32,
    created_at: DateTime<Utc>,
    edited: Option<FakeEdit>,
}

/// Who has changed a text last, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FakeEdit {
    by: String,
    at: DateTime<Utc>,
}

/// A request that was answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeRequest {
    /// `GET` and so on.
    pub method: String,
    /// With the query.
    pub path: String,
    /// Of the answer.
    pub status: u16,
}

#[derive(Debug, Clone)]
struct FakeEvent {
    id: u64,
    what: &'static str,
    by: String,
    label: Option<String>,
    at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct Entry {
    issue: FakeIssue,
    is_pull_request: bool,
    events: Vec<FakeEvent>,
    updated_at: DateTime<Utc>,
    edited: Option<FakeEdit>,
}

#[derive(Debug)]
struct Repo {
    id: u64,
    name: String,
    former: Vec<String>,
    has_issues: bool,
    is_archived: bool,
    /// Labels that issues can have.
    labels: BTreeSet<String>,
    roles: BTreeMap<String, Role>,
    /// The names of roles that an organisation has made up, by who has them.
    role_names: BTreeMap<String, String>,
    entries: Vec<Entry>,
    last_number: u64,
    /// Where issues went that are not here any more; `None` if they were deleted.
    gone: BTreeMap<u64, Option<(u64, u64)>>,
}

#[derive(Debug)]
struct Planned {
    method: String,
    part: String,
    fault: Fault,
    times: usize,
}

#[derive(Debug)]
struct State {
    url: String,
    account: String,
    is_app: bool,
    token: String,
    scopes: Option<String>,
    accounts: BTreeSet<String>,
    repositories: Vec<Repo>,
    last_id: u64,
    now: DateTime<Utc>,
    page_size: usize,
    shows_nothing: bool,
    may_ask_for_edits: bool,
    faults: Vec<Planned>,
    requests: Vec<FakeRequest>,
}

/// The simulated GitHub. It stops when this is dropped.
#[derive(Debug)]
pub struct FakeGithub {
    state: Arc<Mutex<State>>,
    url: String,
    server: JoinHandle<()>,
}

impl Drop for FakeGithub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl FakeGithub {
    /// Starts one on a free port. [`Self::token`] belongs to `account`, which may write to every
    /// repository.
    pub async fn start(account: &str) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(State {
            url: url.clone(),
            account: account.to_owned(),
            is_app: false,
            token: TOKEN.to_owned(),
            scopes: None,
            accounts: BTreeSet::from([account.to_owned()]),
            repositories: Vec::new(),
            last_id: 1_000,
            now: Utc::now().trunc_subsecs(0),
            page_size: 100,
            shows_nothing: false,
            may_ask_for_edits: true,
            faults: Vec::new(),
            requests: Vec::new(),
        }));
        let app = Router::new().fallback(answer).with_state(state.clone());
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                tracing::error!(%error, "the simulated GitHub stopped");
            }
        });
        Ok(FakeGithub { state, url, server })
    }

    /// The address of its API.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The token it accepts.
    pub fn token(&self) -> Token {
        // Nothing in it that a token cannot have.
        Token::new(TOKEN).expect("a valid token")
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // --- setting it up ---

    /// Adds a repository, `acme/shop`.
    pub fn add_repository(&self, name: &str) {
        let mut state = self.state();
        let id = state.id();
        let roles = BTreeMap::from([(state.account.clone(), Role::Write)]);
        state.repositories.push(Repo {
            id,
            name: name.to_owned(),
            former: Vec::new(),
            has_issues: true,
            is_archived: false,
            labels: BTreeSet::new(),
            roles,
            role_names: BTreeMap::new(),
            entries: Vec::new(),
            last_number: 0,
            gone: BTreeMap::new(),
        });
    }

    /// Gives somebody a role in a repository. Everybody else can read; of Apps, GitHub does
    /// not say what they may do.
    pub fn allow(&self, repository: &str, login: &str, role: Role) {
        let mut state = self.state();
        state.accounts.insert(login.to_owned());
        let repo = state.repository(repository);
        repo.roles.insert(login.to_owned(), role);
        repo.role_names.remove(login);
    }

    /// Gives somebody a role that an organisation has made up and that allows at least what
    /// `role` does.
    pub fn allow_as(&self, repository: &str, login: &str, name: &str, role: Role) {
        self.allow(repository, login, role);
        let mut state = self.state();
        let names = &mut state.repository(repository).role_names;
        names.insert(login.to_owned(), name.to_owned());
    }

    /// Has an account, a person's or an App's, that has no role anywhere.
    pub fn add_account(&self, login: &str) {
        self.state().accounts.insert(login.to_owned());
    }

    /// Creates a label in a repository. For issues it does not have to exist here.
    pub fn add_label(&self, repository: &str, label: &str) {
        let mut state = self.state();
        let labels = &mut state.repository(repository).labels;
        labels.insert(label.to_owned());
    }

    /// Turns the issues of a repository off or on.
    pub fn set_issues(&self, repository: &str, on: bool) {
        self.state().repository(repository).has_issues = on;
    }

    /// Archives a repository, so that nothing in it can be changed, or undoes that.
    pub fn set_archived(&self, repository: &str, archived: bool) {
        self.state().repository(repository).is_archived = archived;
    }

    /// Has GitHub say what the token is good for, `repo, read:org` for example, as it does for
    /// tokens of the older sort.
    pub fn set_scopes(&self, scopes: &str) {
        self.state().scopes = Some(scopes.to_owned());
    }

    /// Has the token belong to a GitHub App, which may not ask who it is.
    pub fn is_app(&self) {
        self.state().is_app = true;
    }

    /// Exchanges the token, so that [`Self::token`] is not accepted any more.
    pub fn revoke_token(&self) {
        self.state().token = "another".to_owned();
    }

    /// Gives lists out in pages of at most this size, whatever is asked for.
    pub fn page_size(&self, size: usize) {
        self.state().page_size = size.max(1);
    }

    /// Has GitHub not say any more what it shows of a text, or say it again.
    pub fn show_nothing(&self, nothing: bool) {
        self.state().shows_nothing = nothing;
    }

    /// Has the token be refused by the GraphQL API, or accepted again.
    pub fn allow_graphql(&self, allowed: bool) {
        self.state().may_ask_for_edits = allowed;
    }

    /// Lets time pass.
    pub fn wait(&self, seconds: i64) {
        self.state().now += Duration::seconds(seconds);
    }

    /// Has the next `times` requests fail that have this method and `part` in their path or
    /// query. Of several faults for a request, the first planned comes first.
    pub fn fail(&self, method: &str, part: &str, fault: Fault, times: usize) {
        self.state().faults.push(Planned {
            method: method.to_owned(),
            part: part.to_owned(),
            fault,
            times,
        });
    }

    /// Forgets all faults that are still planned.
    pub fn recover(&self) {
        self.state().faults.clear();
    }

    // --- playing people ---

    /// Somebody opens an issue. Returns its number.
    pub fn open_issue(&self, repository: &str, by: &str, title: &str, body: &str) -> u64 {
        self.state().open(repository, by, title, body, false)
    }

    /// Somebody opens a pull request. Returns its number.
    pub fn open_pull_request(&self, repository: &str, by: &str, title: &str) -> u64 {
        self.state().open(repository, by, title, "", true)
    }

    /// Somebody sets a label.
    pub fn label(&self, repository: &str, number: u64, by: &str, label: &str) {
        self.state().change(repository, number, |entry, now, id| {
            entry.issue.labels.push(label.to_owned());
            entry.happened(id, "labeled", by, Some(label), now);
        });
    }

    /// Somebody takes a label off.
    pub fn unlabel(&self, repository: &str, number: u64, by: &str, label: &str) {
        self.state().change(repository, number, |entry, now, id| {
            entry.issue.labels.retain(|l| !same(l, label));
            entry.happened(id, "unlabeled", by, Some(label), now);
        });
    }

    /// Somebody comments. Returns the id of the comment.
    pub fn comment(&self, repository: &str, number: u64, by: &str, body: &str) -> u64 {
        let mut state = self.state();
        state.change(repository, number, |entry, now, id| {
            entry.comment(id, by, body, now);
        })
    }

    /// Somebody deletes a comment.
    pub fn delete_comment(&self, repository: &str, number: u64, comment: u64) {
        self.state().change(repository, number, |entry, _, _| {
            entry.issue.comments.retain(|c| c.id != comment);
        });
    }

    /// Somebody changes the text of an issue. GitHub keeps no event of that.
    pub fn edit(&self, repository: &str, number: u64, by: &str, body: &str) {
        self.state().change(repository, number, |entry, at, _| {
            entry.issue.body = body.to_owned();
            entry.edited = Some(FakeEdit { by: by.into(), at });
        });
    }

    /// Somebody changes the title of an issue.
    pub fn rename(&self, repository: &str, number: u64, by: &str, title: &str) {
        self.state().change(repository, number, |entry, now, id| {
            entry.issue.title = title.to_owned();
            entry.happened(id, "renamed", by, None, now);
        });
    }

    /// Somebody changes a comment, which can be that of somebody else.
    pub fn edit_comment(&self, repository: &str, number: u64, comment: u64, by: &str, body: &str) {
        self.state().change(repository, number, |entry, at, _| {
            let mut comments = entry.issue.comments.iter_mut();
            if let Some(comment) = comments.find(|c| c.id == comment) {
                comment.change(by, body, at);
            }
        });
    }

    /// Somebody closes an issue.
    pub fn close(&self, repository: &str, number: u64, by: &str) {
        self.state().change(repository, number, |entry, now, id| {
            entry.set_open(false, Some("completed"), by, id, now);
        });
    }

    /// Somebody opens an issue again.
    pub fn reopen(&self, repository: &str, number: u64, by: &str) {
        self.state().change(repository, number, |entry, now, id| {
            entry.set_open(true, None, by, id, now);
        });
    }

    /// Somebody deletes an issue.
    pub fn delete_issue(&self, repository: &str, number: u64) {
        let mut state = self.state();
        let repo = state.repository(repository);
        repo.entries.retain(|e| e.issue.number != number);
        repo.gone.insert(number, None);
    }

    /// Somebody moves an issue to another repository. Returns its new number.
    pub fn transfer_issue(&self, repository: &str, number: u64, to: &str) -> u64 {
        let mut state = self.state();
        let mut entry = state.entry(repository, number).clone();
        let target = state.repository(to);
        target.last_number += 1;
        let (id, new) = (target.id, target.last_number);
        entry.issue.number = new;
        target.entries.push(entry);
        let repo = state.repository(repository);
        repo.entries.retain(|e| e.issue.number != number);
        repo.gone.insert(number, Some((id, new)));
        new
    }

    /// Somebody gives a repository another name. The old one still leads to it.
    pub fn rename_repository(&self, repository: &str, to: &str) {
        let mut state = self.state();
        let repo = state.repository(repository);
        let old = std::mem::replace(&mut repo.name, to.to_owned());
        repo.former.push(old);
    }

    // --- looking at it ---

    /// An issue as it is now.
    pub fn issue(&self, repository: &str, number: u64) -> FakeIssue {
        self.state().entry(repository, number).issue.clone()
    }

    /// All issues of a repository, without the pull requests.
    pub fn issues(&self, repository: &str) -> Vec<FakeIssue> {
        let mut state = self.state();
        let entries = state.repository(repository).entries.iter();
        let issues = entries.filter(|e| !e.is_pull_request);
        issues.map(|e| e.issue.clone()).collect()
    }

    /// All requests so far.
    pub fn requests(&self) -> Vec<FakeRequest> {
        self.state().requests.clone()
    }
}

impl Entry {
    fn happened(
        &mut self,
        id: u64,
        what: &'static str,
        by: &str,
        label: Option<&str>,
        at: DateTime<Utc>,
    ) {
        self.events.push(FakeEvent {
            id,
            what,
            by: by.to_owned(),
            label: label.map(str::to_owned),
            at,
        });
    }

    fn comment(&mut self, id: u64, by: &str, body: &str, at: DateTime<Utc>) {
        self.issue.comments.push(FakeComment {
            id,
            author: by.to_owned(),
            body: body.to_owned(),
            edits: 0,
            created_at: at,
            edited: None,
        });
    }

    fn set_open(&mut self, open: bool, reason: Option<&str>, by: &str, id: u64, at: DateTime<Utc>) {
        self.issue.reason = reason.map(str::to_owned);
        if self.issue.is_open != open {
            self.issue.is_open = open;
            let what = if open { "reopened" } else { "closed" };
            self.happened(id, what, by, None, at);
        }
    }

    fn node_id(&self, repo: &Repo) -> String {
        format!("I_{}_{}", repo.id, self.issue.number)
    }

    fn json(&self, repo: &Repo, url: &str) -> Value {
        let issue = &self.issue;
        let html = format!("{url}/{}/issues/{}", repo.name, issue.number);
        let labels: Vec<Value> = issue.labels.iter().map(|l| json!({ "name": l })).collect();
        let mut json = json!({
            "node_id": self.node_id(repo),
            "number": issue.number,
            "title": issue.title,
            "body": issue.body,
            "body_html": html::html(&issue.body),
            "state": if issue.is_open { "open" } else { "closed" },
            "state_reason": issue.reason,
            "labels": labels,
            "user": user(&issue.author),
            "html_url": html,
            "comments": issue.comments.len(),
            "updated_at": self.updated_at,
        });
        if self.is_pull_request {
            json["pull_request"] = json!({ "html_url": html });
        }
        json
    }
}

impl FakeEvent {
    fn json(&self) -> Value {
        let mut json = json!({
            "id": self.id,
            "event": self.what,
            "actor": user(&self.by),
            "created_at": self.at,
        });
        if let Some(label) = &self.label {
            json["label"] = json!({ "name": label });
        }
        json
    }
}

impl FakeComment {
    fn change(&mut self, by: &str, body: &str, at: DateTime<Utc>) {
        self.body = body.to_owned();
        self.edits += 1;
        self.edited = Some(FakeEdit { by: by.into(), at });
    }

    fn node_id(&self) -> String {
        format!("IC_{}", self.id)
    }

    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "node_id": self.node_id(),
            "body": self.body,
            "body_html": html::html(&self.body),
            "user": user(&self.author),
            "created_at": self.created_at,
        })
    }
}

fn user(login: &str) -> Value {
    let kind = if login.ends_with("[bot]") {
        "Bot"
    } else {
        "User"
    };
    json!({ "login": login, "type": kind })
}

impl State {
    fn id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn tick(&mut self) -> DateTime<Utc> {
        let next = self.now + STEP;
        self.now = next.max(Utc::now().trunc_subsecs(0));
        self.now
    }

    fn repository(&mut self, name: &str) -> &mut Repo {
        let mut all = self.repositories.iter_mut();
        let found = all.find(|r| same(&r.name, name));
        found.unwrap_or_else(|| panic!("there is no repository {name}"))
    }

    fn entry(&mut self, repository: &str, number: u64) -> &mut Entry {
        let mut entries = self.repository(repository).entries.iter_mut();
        let found = entries.find(|e| e.issue.number == number);
        found.unwrap_or_else(|| panic!("there is no issue {repository}#{number}"))
    }

    fn open(&mut self, repository: &str, by: &str, title: &str, body: &str, pull: bool) -> u64 {
        let now = self.tick();
        let repo = self.repository(repository);
        repo.last_number += 1;
        repo.entries.push(Entry {
            issue: FakeIssue {
                number: repo.last_number,
                title: title.to_owned(),
                body: body.to_owned(),
                author: by.to_owned(),
                labels: Vec::new(),
                is_open: true,
                reason: None,
                comments: Vec::new(),
            },
            is_pull_request: pull,
            events: Vec::new(),
            updated_at: now,
            edited: None,
        });
        repo.last_number
    }

    /// Changes an issue. `edit` gets the time and a new id, which is returned.
    fn change(
        &mut self,
        repository: &str,
        number: u64,
        edit: impl FnOnce(&mut Entry, DateTime<Utc>, u64),
    ) -> u64 {
        let (now, id) = (self.tick(), self.id());
        let entry = self.entry(repository, number);
        edit(entry, now, id);
        entry.updated_at = now;
        id
    }

    /// The fault planned for a request, if any.
    fn fault(&mut self, method: &str, path: &str) -> Option<Fault> {
        let mut faults = self.faults.iter_mut();
        let planned =
            faults.find(|p| p.times > 0 && p.method == method && path.contains(&p.part))?;
        planned.times -= 1;
        Some(planned.fault)
    }
}

// --- the API ------------------------------------------------------------------------------------

/// An answer before it is written.
struct Reply {
    status: u16,
    body: Value,
    headers: Vec<(&'static str, String)>,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        body,
        headers: Vec::new(),
    }
}

fn refusal(status: u16, message: &str) -> Reply {
    reply(status, json!({ "message": message }))
}

fn redirect(status: u16, to: String) -> Reply {
    let mut reply = refusal(status, "Moved");
    reply.headers.push(("location", to));
    reply
}

async fn answer(
    Shared(state): Shared<Arc<Mutex<State>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let path = uri.path_and_query().map_or("/", |p| p.as_str()).to_owned();
    let expected = format!("Bearer {}", state.token);
    let given = headers.get(header::AUTHORIZATION);
    let mut fault = None;
    let mut reply = if given.map(|given| given.as_bytes()) != Some(expected.as_bytes()) {
        refusal(401, "Bad credentials")
    } else {
        fault = state.fault(method.as_str(), &path);
        match fault {
            Some(Fault::Status(status)) => refusal(status, "Simulated failure"),
            Some(Fault::Limit(seconds)) => {
                let mut reply = refusal(403, "You have exceeded a secondary rate limit");
                reply.headers.push(("retry-after", seconds.to_string()));
                reply
            }
            Some(Fault::EmptyList) => reply(200, json!([])),
            Some(Fault::LostAnswer) => {
                state.route(&method, &path, &body);
                refusal(502, "Server Error")
            }
            Some(Fault::CutOff) | None => state.route(&method, &path, &body),
        }
    };
    let accept = headers.get(header::ACCEPT);
    let is_full = accept.is_some_and(|a| a.as_bytes() == b"application/vnd.github.full+json");
    if !is_full || state.shows_nothing {
        without_html(&mut reply.body);
    }
    let mut response = finish(reply, &headers);
    if fault == Some(Fault::CutOff) {
        let cut =
            futures_util::stream::once(async { Err::<Bytes, _>(io::Error::other("cut off")) });
        *response.body_mut() = Body::from_stream(cut);
    }
    let scopes = state.scopes.as_ref().and_then(|s| s.parse().ok());
    if let Some(scopes) = scopes {
        response.headers_mut().insert("x-oauth-scopes", scopes);
    }
    state.requests.push(FakeRequest {
        method: method.to_string(),
        path,
        status: response.status().as_u16(),
    });
    response
}

/// GitHub only says how it shows a text if it is asked for that.
fn without_html(body: &mut Value) {
    match body {
        Value::Array(all) => all.iter_mut().for_each(without_html),
        Value::Object(one) => drop(one.remove("body_html")),
        _ => {}
    }
}

/// A part of a path without the escapes of addresses.
fn decoded(part: &str) -> String {
    let mut bytes = Vec::with_capacity(part.len());
    let mut rest = part.as_bytes();
    while let Some((first, others)) = rest.split_first() {
        let hex = others
            .get(..2)
            .and_then(|hex| std::str::from_utf8(hex).ok());
        let code = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let (b'%', Some(code)) = (first, code) {
            bytes.push(code);
            rest = &others[2..];
        } else {
            bytes.push(*first);
            rest = others;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Writes the answer, or says that nothing has changed since the caller asked.
fn finish(reply: Reply, headers: &HeaderMap) -> Response {
    let body = match reply.status {
        204 => String::new(),
        _ => reply.body.to_string(),
    };
    let mut response = Response::builder().status(reply.status);
    let mut hasher = DefaultHasher::new();
    (&body, &reply.headers).hash(&mut hasher);
    let tag = format!("\"{:x}\"", hasher.finish());
    for (name, value) in reply.headers {
        response = response.header(name, value);
    }
    let mut body = Body::from(body);
    if reply.status == 200 {
        let known = headers.get(header::IF_NONE_MATCH);
        if known.is_some_and(|known| known.as_bytes() == tag.as_bytes()) {
            response = response.status(304);
            body = Body::empty();
        }
        response = response.header(header::ETAG, tag);
    }
    response.body(body).unwrap_or_else(|_| {
        let mut broken = Response::new(Body::empty());
        *broken.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        broken
    })
}

impl State {
    fn route(&mut self, method: &Method, path: &str, body: &[u8]) -> Reply {
        let Ok(url) = Url::parse(&format!("{}{path}", self.url)) else {
            return refusal(400, "Bad request");
        };
        let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
        let segments = url.path().trim_matches('/').split('/').map(decoded);
        let segments: Vec<String> = segments.collect();
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let (at, rest) = match segments.as_slice() {
            ["user"] if self.is_app => {
                return refusal(403, "Resource not accessible by integration")
            }
            ["user"] => return reply(200, user(&self.account)),
            ["graphql"] if method == Method::POST => return self.edits(&body),
            ["users", login] => {
                let mut accounts = self.accounts.iter();
                return match accounts.find(|a| same(a, login)) {
                    Some(login) => reply(200, user(login)),
                    None => refusal(404, "Not Found"),
                };
            }
            ["repositories", id, rest @ ..] => {
                let mut repositories = self.repositories.iter();
                (repositories.position(|r| r.id.to_string() == *id), rest)
            }
            ["repos", owner, name, rest @ ..] => {
                let name = format!("{owner}/{name}");
                let mut repositories = self.repositories.iter();
                let at = repositories.position(|r| same(&r.name, &name));
                let is_former = |r: &&Repo| r.former.iter().any(|f| same(f, &name));
                let moved = self.repositories.iter().find(is_former);
                if let (None, Some(repo)) = (at, moved) {
                    let status = if method == Method::GET { 301 } else { 307 };
                    let rest: String = rest.iter().map(|s| format!("/{s}")).collect();
                    let to = format!("{}/repositories/{}{rest}", self.url, repo.id);
                    return redirect(status, to);
                }
                (at, rest)
            }
            _ => (None, segments.as_slice()),
        };
        match at {
            Some(at) => self.in_repository(at, method, rest, &query, &body),
            None => refusal(404, "Not Found"),
        }
    }

    /// The answer to the one question of the bridge to the GraphQL API, which says that something
    /// is wrong in its own way.
    fn edits(&self, body: &Value) -> Reply {
        let error = |kind: &str, why: &str| {
            let errors = json!([{ "type": kind, "message": why }]);
            reply(200, json!({ "data": null, "errors": errors }))
        };
        if body["query"] != EDITS {
            return error(
                "undefinedField",
                "This is not the question that is known here",
            );
        }
        if !self.may_ask_for_edits {
            let why = "Resource not accessible by personal access token";
            return error("FORBIDDEN", why);
        }
        let mut nodes = Vec::new();
        for id in body["variables"]["ids"].as_array().into_iter().flatten() {
            let mut entries = self
                .repositories
                .iter()
                .flat_map(|r| r.entries.iter().map(move |e| (r, e)));
            let edited = entries.find_map(|(repo, entry)| {
                let mut comments = entry.issue.comments.iter();
                match *id == entry.node_id(repo) {
                    true => Some(&entry.edited),
                    false => comments.find(|c| *id == c.node_id()).map(|c| &c.edited),
                }
            });
            let Some(edited) = edited else {
                return error(
                    "NOT_FOUND",
                    "Could not resolve to a node with that global id",
                );
            };
            let editor = edited.as_ref().map(|edit| {
                // The GraphQL API names Apps without what the other one has at the end.
                match edit.by.strip_suffix("[bot]") {
                    Some(app) => json!({ "__typename": "Bot", "login": app }),
                    None => json!({ "__typename": "User", "login": edit.by }),
                }
            });
            let at = edited.as_ref().map(|edit| edit.at);
            nodes.push(json!({ "lastEditedAt": at, "editor": editor }));
        }
        reply(200, json!({ "data": { "nodes": nodes } }))
    }

    fn in_repository(
        &mut self,
        at: usize,
        method: &Method,
        path: &[&str],
        query: &BTreeMap<String, String>,
        body: &Value,
    ) -> Reply {
        let repo = &self.repositories[at];
        let name = repo.name.clone();
        let number = |n: &str| n.parse::<u64>().unwrap_or(0);
        let own_role = repo.role(&self.account);
        if repo.is_archived && method != Method::GET {
            return refusal(403, "Repository was archived so is read-only.");
        }
        if !repo.has_issues && path.first() == Some(&"issues") {
            return refusal(410, "Issues are disabled for this repo");
        }
        match (method.as_str(), path) {
            ("GET", []) => {
                // For an App, this says nothing.
                let role = own_role.filter(|_| !self.is_app).unwrap_or(Role::Read);
                let json = json!({
                    "id": repo.id,
                    "full_name": name,
                    "private": false,
                    "has_issues": repo.has_issues,
                    "archived": repo.is_archived,
                    "permissions": role.permissions(),
                });
                reply(200, json)
            }
            ("GET", ["labels", label]) => match repo.labels.iter().find(|l| same(l, label)) {
                Some(label) => reply(200, json!({ "name": label })),
                None => refusal(404, "Not Found"),
            },
            ("GET", ["issues"]) => {
                let mut entries: Vec<_> =
                    repo.entries.iter().filter(|e| e.is_asked(query)).collect();
                if query.get("direction").map(String::as_str) != Some("asc") {
                    entries.reverse();
                }
                let all = entries.iter().map(|e| e.json(repo, &self.url)).collect();
                self.paged(repo, path, query, all)
            }
            ("GET", ["collaborators", login, "permission"]) => {
                if !self.is_app && own_role < Some(Role::Write) {
                    let why = "Must have push access to view collaborator permission.";
                    return refusal(403, why);
                }
                if login.ends_with("[bot]") {
                    return refusal(404, &format!("{login} is not a user"));
                }
                let role = repo.role(login).unwrap_or(Role::Read);
                let (permission, name) = role.names();
                let mut names = repo.role_names.iter();
                let made_up = names.find(|(of, _)| same(of, login));
                let mut user = user(login);
                user["permissions"] = role.permissions();
                let json = json!({
                    "permission": permission,
                    "role_name": made_up.map_or(name, |(_, name)| name),
                    "user": user,
                });
                reply(200, json)
            }
            ("POST", ["issues"]) => {
                let title = body["title"].as_str().unwrap_or_default().to_owned();
                let text = body["body"].as_str().unwrap_or_default().to_owned();
                if title.is_empty() || size(&title) > 256 || size(&text) > MAX_BODY {
                    return refusal(422, "Validation Failed");
                }
                let by = self.account.clone();
                let number = self.open(&name, &by, &title, &text, false);
                let repo = &self.repositories[at];
                match repo.entry(number) {
                    Some(entry) => reply(201, entry.json(repo, &self.url)),
                    None => refusal(500, "Lost"),
                }
            }
            ("PATCH", ["issues", "comments", id]) => {
                let text = body["body"].as_str().unwrap_or_default().to_owned();
                self.patch_comment(at, number(id), Some(&text))
            }
            ("DELETE", ["issues", "comments", id]) => self.patch_comment(at, number(id), None),
            (_, ["issues", n, rest @ ..]) => {
                let n = number(n);
                let Some(entry) = repo.entry(n) else {
                    return match repo.gone.get(&n) {
                        Some(Some((id, new))) => {
                            let to = format!("{}/repositories/{id}/issues/{new}", self.url);
                            redirect(301, to)
                        }
                        Some(None) => refusal(410, "This issue was deleted"),
                        None => refusal(404, "Not Found"),
                    };
                };
                match (method.as_str(), rest) {
                    ("GET", []) => reply(200, entry.json(repo, &self.url)),
                    ("GET", ["events"]) => {
                        let all = entry.events.iter().map(FakeEvent::json).collect();
                        self.paged(repo, path, query, all)
                    }
                    ("GET", ["comments"]) => {
                        let all = entry.issue.comments.iter().map(FakeComment::json);
                        self.paged(repo, path, query, all.collect())
                    }
                    ("PATCH", []) => self.patch(at, n, body),
                    ("POST", ["comments"]) => {
                        let text = body["body"].as_str().unwrap_or_default().to_owned();
                        if text.is_empty() || size(&text) > MAX_BODY {
                            return refusal(422, "Validation Failed");
                        }
                        let by = self.account.clone();
                        self.change(&name, n, |entry, now, id| {
                            entry.comment(id, &by, &text, now)
                        });
                        let entry = self.repositories[at].entry(n);
                        match entry.and_then(|e| e.issue.comments.last()) {
                            Some(comment) => reply(201, comment.json()),
                            None => refusal(500, "Lost"),
                        }
                    }
                    _ => refusal(404, "Not Found"),
                }
            }
            _ => refusal(404, "Not Found"),
        }
    }

    fn patch(&mut self, at: usize, number: u64, body: &Value) -> Reply {
        let by = self.account.clone();
        let repo = &self.repositories[at];
        let name = repo.name.clone();
        let role = repo.role(&by).unwrap_or(Role::Read);
        let is_author = repo.entry(number).is_some_and(|e| e.issue.author == by);
        if role < Role::Triage && !is_author {
            return refusal(403, "Must have admin rights to Repository.");
        }
        let open = body["state"].as_str() != Some("closed");
        let reason = body["state_reason"].as_str();
        self.change(&name, number, |entry, now, id| {
            entry.set_open(open, reason, &by, id, now);
        });
        let repo = &self.repositories[at];
        match repo.entry(number) {
            Some(entry) => reply(200, entry.json(repo, &self.url)),
            None => refusal(500, "Lost"),
        }
    }

    /// Changes a comment, or deletes it without a text.
    fn patch_comment(&mut self, at: usize, id: u64, text: Option<&str>) -> Reply {
        if text.is_some_and(|text| text.is_empty() || size(text) > MAX_BODY) {
            return refusal(422, "Validation Failed");
        }
        let now = self.tick();
        let by = self.account.clone();
        for entry in &mut self.repositories[at].entries {
            let comments = &mut entry.issue.comments;
            let Some(i) = comments.iter().position(|c| c.id == id) else {
                continue;
            };
            entry.updated_at = now;
            let Some(text) = text else {
                comments.remove(i);
                return reply(204, Value::Null);
            };
            comments[i].change(&by, text, now);
            return reply(200, comments[i].json());
        }
        refusal(404, "Not Found")
    }

    /// One page of a list, with links to the others as GitHub gives them.
    fn paged(
        &self,
        repo: &Repo,
        path: &[&str],
        query: &BTreeMap<String, String>,
        all: Vec<Value>,
    ) -> Reply {
        let number = |name: &str, default: usize| {
            let given = query.get(name).and_then(|n| n.parse::<usize>().ok());
            given.unwrap_or(default).max(1)
        };
        let size = number("per_page", 30).min(100).min(self.page_size);
        let page = number("page", 1);
        let pages = all.len().div_ceil(size).max(1);
        let link = |page: usize, rel: &str| {
            let mut url = format!("{}/repositories/{}/{}?", self.url, repo.id, path.join("/"));
            for (name, value) in query.iter().filter(|(name, _)| *name != "page") {
                url += &format!("{name}={}&", value.replace(' ', "%20"));
            }
            format!("<{url}page={page}>; rel=\"{rel}\"")
        };
        let from = (page - 1).saturating_mul(size);
        let part: Vec<Value> = all.into_iter().skip(from).take(size).collect();
        let mut reply = reply(200, Value::Array(part));
        if page < pages {
            let links = [link(page + 1, "next"), link(pages, "last")];
            reply.headers.push(("link", links.join(", ")));
        }
        reply
    }
}

impl Repo {
    fn role(&self, login: &str) -> Option<Role> {
        let mut roles = self.roles.iter();
        let found = roles.find(|(name, _)| same(name, login));
        found.map(|(_, role)| *role)
    }

    fn entry(&self, number: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.issue.number == number)
    }
}

impl Entry {
    /// Whether a list with these parameters has the issue.
    fn is_asked(&self, query: &BTreeMap<String, String>) -> bool {
        let get = |name: &str| query.get(name).map(String::as_str);
        let state = match get("state").unwrap_or("open") {
            "all" => true,
            state => (state == "open") == self.issue.is_open,
        };
        let has = |label: &str| self.issue.labels.iter().any(|l| same(l, label));
        let labels = get("labels").unwrap_or_default().split(',');
        let since = get("since").and_then(|since| since.parse::<DateTime<Utc>>().ok());
        state
            && labels.filter(|l| !l.is_empty()).all(has)
            && since.map_or(true, |since| self.updated_at >= since)
    }
}
