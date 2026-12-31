//! The media of a whole session (`<leader>i`, and a tile's viewer) beyond its loaded messages: the pages they leave
//! out, read newest first in the background and kept for the last few sessions. An inline file of an unloaded message
//! keeps the hash of its bytes rather than the bytes ([`model::lazy_uri`]), which [`super::files`] reads back from the
//! message once shown.

use std::collections::HashSet;

use futures_util::StreamExt;
use opencode_api::client::Client;
use opencode_api::error::Error;
use opencode_api::generated::{LocationRef, SessionInboxInfo};
use opencode_store::State;
use opentui::app::TaskHandle;

use super::model::{self, MediaItem};
use super::{checks, viewer};
use crate::prelude::*;
use crate::routes::session::{history, queued};

/// The sessions whose scans are kept, the least recently asked for going first.
const SESSIONS: usize = 8;
/// The files replies name that are checked at once.
const CHECKS: usize = 4;

/// The media of a message, by its id: `None` for a loaded message, whose media the store has.
type Group = (String, Option<Vec<MediaItem>>);

/// An exact identity for a gallery projected from a current scan. The token
/// owns no gallery data and changes whenever the scan can affect its items.
pub(super) struct ProjectionStamp {
    scan: Rc<()>,
    revision: u64,
    found: usize,
    memo: u64,
}

impl ProjectionStamp {
    pub(super) fn matches(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.scan, &other.scan)
            && self.revision == other.revision
            && self.found == other.found
            && self.memo == other.memo
    }

    pub(super) fn memo(&self) -> u64 {
        self.memo
    }
}

pub(crate) struct Scan {
    session: SessionID,
    projection: Rc<()>,
    /// The message of the revert staged when it started.
    boundary: Option<String>,
    /// The transcript window it started in, which a committed revert ends.
    incarnation: u64,
    /// The messages it met, newest first.
    groups: Vec<Group>,
    /// The newest message it met, never a prompt waiting in the inbox: the loaded messages after it came later.
    head: Option<String>,
    revert: Revert,
    /// The page to read next, from the newest without a cursor; `None` once all are read.
    next: Option<Option<(String, bool)>>,
    /// Opaque tokens of pages successfully consumed by this scan. Failed or paused requests don't count.
    seen: HashSet<String>,
    task: Option<TaskHandle>,
    /// The check of the videos loaded replies name.
    check: Option<TaskHandle>,
    /// `<leader>i` or a tile waits for the viewer, which opens at the item, if any, once the gallery holds it.
    open: Option<Option<MediaItem>>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        for task in [self.task.take(), self.check.take()].into_iter().flatten() {
            task.abort();
        }
    }
}

/// [`history::Latest`]'s revert over every message, fed newest first: the staged revert's message and the messages
/// after it hide by position, as an id sorts nowhere in particular, and a session without that message hides none.
#[derive(Default)]
struct Revert {
    /// The boundary while it is still ahead.
    boundary: Option<String>,
    /// The groups past it, which show only if the session lacks it.
    held: Vec<Group>,
}

impl Revert {
    fn feed(&mut self, id: &str, items: Option<Vec<MediaItem>>, kept: &mut Vec<Group>) {
        if self.boundary.as_deref() == Some(id) {
            self.boundary = None;
            self.held = Vec::new();
        } else if items.as_ref().is_none_or(|items| !items.is_empty()) {
            let group = (id.to_owned(), items);
            if self.boundary.is_some() { self.held.push(group) } else { kept.push(group) }
        }
    }

    /// The page started at our boundary but did not copy the groups already held here.
    fn merge(&mut self, page: Self) {
        self.boundary = page.boundary;
        if self.boundary.is_some() {
            self.held.extend(page.held);
        } else {
            self.held = Vec::new();
        }
    }

    /// Every message was fed.
    fn end(&mut self, kept: &mut Vec<Group>) {
        if self.boundary.take().is_some() {
            kept.append(&mut self.held);
        }
    }
}

impl Scan {
    fn new(state: &State, session: &SessionID) -> Self {
        let boundary = boundary(state, session).map(str::to_owned);
        let revert = Revert { boundary: boundary.clone(), held: Vec::new() };
        let mut scan = Self {
            session: session.clone(),
            projection: Rc::new(()),
            boundary,
            incarnation: state.incarnation(session),
            groups: Vec::new(),
            head: None,
            revert,
            next: Some(None),
            seen: HashSet::new(),
            task: None,
            check: None,
            open: None,
        };
        if !history::reaches_tail(state, session) {
            return scan;
        }
        // The loaded messages, which keep their media in the store, lead to the older pages. The prompts waiting in the
        // inbox show from the store wherever they go.
        let pending: HashSet<&str> = state.pending(session).iter().map(|item| item.id()).collect();
        for id in state.messages(session).iter().map(SessionMessageInfo::id).filter(|id| !pending.contains(id)).rev() {
            scan.head.get_or_insert_with(|| id.to_owned());
            scan.revert.feed(id, None, &mut scan.groups);
        }
        scan.next = state.older_messages(session).map(|(cursor, asc)| Some((cursor.to_owned(), asc)));
        if scan.next.is_none() {
            scan.revert.end(&mut scan.groups);
        }
        scan
    }

    /// The server led back to a page already consumed. A later explicit gallery open starts a fresh scan.
    fn stalled(&self) -> bool {
        self.next.as_ref().and_then(Option::as_ref).is_some_and(|(token, _)| self.seen.contains(token))
    }

    /// Whether it still holds for what the store has: the same revert and transcript window, the loaded messages it met
    /// still loaded, and none missed between its newest and the loaded ones.
    fn current(&self, state: &State) -> bool {
        let boundary = boundary(state, &self.session);
        if self.boundary.as_deref() != boundary || self.incarnation != state.incarnation(&self.session) {
            return false;
        }
        let transcript = state.transcript(&self.session);
        let kept = |id: &String| transcript.is_some_and(|transcript| transcript.contains(id));
        let shown = |id: &String| {
            kept(id) && !hidden_ids(state.pending(&self.session), boundary.is_some()).any(|hidden| hidden == id)
        };
        self.groups.iter().chain(&self.revert.held).all(|(id, items)| items.is_some() || kept(id))
            && (!history::reaches_tail(state, &self.session) || self.head.as_ref().is_none_or(shown))
    }

    /// Conservatively invalidate even when new held groups do not yet show,
    /// or EOF merely clears the boundary. A continuing media-free page with
    /// an already known head and the same boundary cannot alter arrange().
    fn projection_changes(&self, page: &Page) -> bool {
        !page.groups.is_empty()
            || !page.revert.held.is_empty()
            || self.revert.boundary != page.revert.boundary
            || (self.head.is_none() && page.head.is_some())
            || page.next.is_none()
    }

    fn stamp(&self, revision: Option<u64>, found: usize, memo: Option<u64>) -> Option<ProjectionStamp> {
        let revision = revision.filter(|revision| *revision != u64::MAX)?;
        if found == usize::MAX {
            return None;
        }
        Some(ProjectionStamp { scan: self.projection.clone(), revision, found, memo: memo.filter(|epoch| *epoch != u64::MAX)? })
    }

    /// Its gallery, with the store's media for the loaded messages and the prompts waiting in the inbox.
    fn items(&self, tui: &Tui, state: &State) -> Vec<MediaItem> {
        let hidden = hidden_ids(state.pending(&self.session), self.boundary.is_some()).collect();
        let live: Vec<_> = loaded(tui, state, &self.session, &hidden).collect();
        let loaded = live.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
        let location = location(state, &self.session);
        let candidates = state.pending(&self.session).iter().rev().filter(|item| {
            self.boundary.is_none() && !hidden.contains(item.id()) && !loaded.contains(item.id())
        });
        // Many queued prompts must not each scan the whole stored gallery. Index only their
        // candidate IDs, and skip the allocation in the common zero/one prompt case.
        let unlisted = (candidates.clone().nth(1).is_some()).then(|| {
            let mut ids: HashSet<_> = candidates.clone().map(|item| item.id()).collect();
            for (met, _) in &self.groups {
                ids.remove(met.as_str());
                if ids.is_empty() {
                    break;
                }
            }
            ids
        });
        let pending = candidates
            .filter(|item| {
                unlisted.as_ref().map_or_else(
                    || !self.groups.iter().any(|(met, _)| met == item.id()),
                    |ids| ids.contains(item.id()),
                )
            })
            .filter_map(|item| model::pending_media(item, location.as_ref(), tui.startup.args.local))
            .collect();
        arrange(&self.groups, self.head.as_deref(), self.boundary.as_deref(), pending, live, &loaded)
    }
}

/// The gallery of a scan's `groups` around the `live` media of the loaded messages, with the `pending` prompts' last,
/// all fed newest first. The loaded messages lie together: the groups before the first loaded one are newer. With none
/// loaded, every group is older when they hold the scan's `head`, and newer when not, as the scan has yet to reach them.
/// A staged revert at `boundary` hides the loaded messages after it, and all of them when they lie after it: when it
/// is not among them and they hold no group the scan kept before it.
fn arrange(
    groups: &[Group],
    head: Option<&str>,
    boundary: Option<&str>,
    pending: Vec<Vec<MediaItem>>,
    live: Vec<(&str, Vec<MediaItem>)>,
    loaded: &HashSet<&str>,
) -> Vec<MediaItem> {
    let window = groups.iter().position(|(id, _)| loaded.contains(id.as_str()));
    let split = match window {
        Some(at) => at,
        None if head.is_some_and(|head| loaded.contains(head)) => 0,
        None => groups.len(),
    };
    let start = match boundary {
        Some(boundary) if loaded.contains(boundary) => {
            live.iter().position(|(id, _)| *id == boundary).map_or(live.len(), |index| index + 1)
        }
        Some(_) if window.is_none() => live.len(),
        _ => 0,
    };
    let unloaded = |(id, _): &&Group| !loaded.contains(id.as_str());
    let newer = groups[..split].iter().rev().filter(unloaded).filter_map(|(_, items)| items.as_ref());
    let older = groups[split..].iter().rev().filter(unloaded).filter_map(|(_, items)| items.as_ref());
    let shown = live.into_iter().skip(start).rev().flat_map(|(_, items)| items);
    older
        .flatten()
        .cloned()
        .chain(shown)
        .chain(newer.flatten().cloned())
        .chain(pending.into_iter().rev().flatten())
        .collect()
}

/// Every image and video of `session`, in order, without the reverted and queued messages it hides: of its loaded
/// messages, and of the pages a current scan read around them.
pub fn gallery(tui: &Tui, session: &SessionID) -> Vec<MediaItem> {
    tui.data.read(|state| {
        let scans = tui.media.scans.borrow();
        match scans.iter().find(|scan| scan.session == *session && scan.current(state)) {
            Some(scan) => scan.items(tui, state),
            None => window(tui, state, session, usize::MAX),
        }
    })
}

/// Whether `session` may show media: its loaded messages show some or name videos not yet checked, a scan found some,
/// or pages no scan has read are left.
pub(crate) fn has_media(tui: &Tui, session: &SessionID) -> bool {
    tui.data.read(|state| {
        let scans = tui.media.scans.borrow();
        // Before the first gallery scan, a paged transcript can show the
        // command without searching the text of its loaded messages.
        if !scans.iter().any(|scan| scan.session == *session)
            && (state.has_more_messages(session) || state.has_newer_messages(session))
        {
            return true;
        }

        window_has_media(tui, state, session)
            || !unchecked(tui, state, session).is_empty()
            || match scans.iter().find(|scan| scan.session == *session && scan.current(state)) {
                Some(scan) => scan.next.is_some() || scan.groups.iter().any(|(_, items)| items.is_some()),
                None => state.has_more_messages(session) || state.has_newer_messages(session),
            }
    })
}

/// Opens the viewer over the gallery of `session` at `item`, each file once, with what it has, and reads the pages it
/// lacks behind it. Without media loaded, or without `item` among it, the viewer opens once a page shows it.
pub fn open_gallery(tui: &Rc<Tui>, session: &SessionID, item: Option<&MediaItem>) {
    // A tile of a message the gallery hides, such as a queued prompt, shows its own item at once: no page holds it.
    if let Some(item) = item.filter(|item| {
        let message = item.id.split(':').next().unwrap_or_default();
        tui.data.read(|state| {
            hidden_ids(state.pending(session), boundary(state, session).is_some()).any(|id| id == message)
        })
    }) {
        return viewer::open(tui, vec![item.clone()], 0, viewer::Playback::default());
    }
    let (items, index) = model::selection(gallery(tui, session), item);
    let Some(index) = index else {
        return start(tui, session, Some(item.cloned()));
    };
    start(tui, session, None);
    open_viewer(tui, session, items, index);
}

fn open_viewer(tui: &Rc<Tui>, session: &SessionID, items: Vec<MediaItem>, index: usize) {
    viewer::open(tui, items, index, viewer::Playback::default());
    let viewer = tui.media.viewer.borrow().clone();
    if let Some(viewer) = viewer {
        viewer.follow(session, reading(tui, session));
    }
}

/// Whether a current scan of `session` reads a page or checks videos.
fn reading(tui: &Tui, session: &SessionID) -> bool {
    tui.data.read(|state| {
        let scans = tui.media.scans.borrow();
        scans.iter().any(|scan| {
            scan.session == *session && (scan.task.is_some() || scan.check.is_some()) && scan.current(state)
        })
    })
}

/// Reads on the pages of `session` a current scan has not, one at a time, and checks the videos loaded replies name.
/// `open`, when given, waits for the viewer to open once media turns up, or says there is none.
fn start(tui: &Rc<Tui>, session: &SessionID, open: Option<Option<MediaItem>>) {
    let current = tui.data.read(|state| {
        tui.media.scans.borrow().iter().position(|scan| {
            scan.session == *session && !scan.stalled() && scan.current(state)
        })
    });
    let mut scan = match current {
        Some(index) => tui.media.scans.borrow_mut().remove(index),
        None => {
            tui.media.scans.borrow_mut().retain(|scan| scan.session != *session);
            tui.data.read(|state| Scan::new(state, session))
        }
    };
    scan.open = open;
    if scan.check.is_none() {
        scan.check = check_loaded(tui, session);
    }
    let idle = scan.task.is_none();
    let mut scans = tui.media.scans.borrow_mut();
    scans.push(scan);
    if scans.len() > SESSIONS {
        scans.remove(0);
    }
    drop(scans);
    *tui.media.has_media.borrow_mut() = None;
    if idle {
        step(tui, session);
    }
    show(tui, session);
}

/// Stops reading pages and checking videos, as the route leaves the session or rich media goes off: asking again reads
/// on.
pub(crate) fn pause(tui: &Tui) {
    for scan in tui.media.scans.borrow_mut().iter_mut() {
        scan.open = None;
        for task in [scan.task.take(), scan.check.take()].into_iter().flatten() {
            task.abort();
        }
    }
}

/// Reads the next page of the scan of `session`, if any is left.
fn step(tui: &Rc<Tui>, session: &SessionID) {
    let mut scans = tui.media.scans.borrow_mut();
    let Some(scan) = scans.iter_mut().find(|scan| scan.session == *session) else { return };
    let Some(cursor) = scan.next.clone() else { return };
    // A scan the store has moved past, as when the window dropped messages it met, starts over.
    if !tui.data.read(|state| scan.current(state)) {
        let open = scan.open.take();
        drop(scans);
        return start(tui, session, open);
    }
    let place = Place {
        location: tui.data.read(|state| location(state, session)),
        local: tui.startup.args.local,
        home: super::mentioned(tui, &|_, _| false).home.map(str::to_owned),
        known: checks::found_files(tui),
    };
    let client = tui.data.remote().media().clone();
    let read = read(client, session.clone(), cursor, scan.revert.boundary.clone(), place);
    let session = session.clone();
    scan.task = Some(tui.app.spawn(read, bind!(tui, |tui, _, result| merge(&tui, &session, result))));
}

/// Where the session is, and the files replies name that are known to exist.
struct Place {
    location: Option<LocationRef>,
    local: bool,
    home: Option<String>,
    known: HashSet<String>,
}

/// What a page added: the groups it kept, its newest message, its own held groups and remaining revert boundary,
/// the next page, and the files its replies name that turned out to exist.
struct Page {
    groups: Vec<Group>,
    head: Option<String>,
    revert: Revert,
    next: Option<(String, bool)>,
    found: HashSet<String>,
}

/// A compact page row while its referenced videos are checked. The original message can
/// contain arbitrary inline file data and reply text, neither is needed after projection.
struct ArchivedRow {
    id: String,
    items: Vec<MediaItem>,
    videos: Vec<VideoMention>,
}

struct VideoMention {
    part: usize,
    index: usize,
    file: String,
    mime: &'static str,
}

fn archive_rows(
    messages: Vec<SessionMessageInfo>,
    session: &str,
    place: &Place,
    boundary: Option<&str>,
) -> (Vec<ArchivedRow>, Option<String>, HashSet<String>) {
    let mut named = HashSet::new();
    let head = messages.first().map(|message| message.id().to_owned());
    let location = place.location.as_ref();
    // Keep parsing the text parts and compacting media bytes as separate
    // contiguous passes, while each text part is still inspected just once.
    // Most messages name no videos, so the candidate staging is sparse.
    let mut mentions = Vec::new();
    if let Some(location) = location {
        for (position, message) in messages.iter().enumerate() {
            if let SessionMessageInfo::Assistant(reply) = message {
                let mut videos = Vec::new();
                model::visit_reply_videos(reply, location, place.home.as_deref(), |part, index, file, mime| {
                    if !place.known.contains(file) && !named.contains(file) {
                        named.insert(file.to_owned());
                    }
                    videos.push(VideoMention { part, index, file: file.to_owned(), mime });
                });
                if !videos.is_empty() {
                    mentions.push((position, videos));
                }
            }
        }
    }
    let mut mentions = mentions.into_iter().peekable();
    let rows = messages
        .iter()
        .enumerate()
        .filter_map(|(position, message)| {
            let items = model::archived_message_media(message, location, place.local, session);
            let videos = mentions.next_if(|(at, _)| *at == position).map_or_else(Vec::new, |(_, videos)| videos);
            // A media-free row has no effect on Revert::feed unless it is
            // the boundary. Keep that marker even when none of its files exist.
            if items.is_empty() && videos.is_empty() && boundary != Some(message.id()) {
                return None;
            }
            Some(ArchivedRow { id: message.id().to_owned(), items, videos })
        })
        .collect();
    drop(messages);
    (rows, head, named)
}

fn archive_groups(rows: Vec<ArchivedRow>, place: &Place, found: &HashSet<String>, revert: &mut Revert) -> Vec<Group> {
    let mut groups = Vec::new();
    for ArchivedRow { id, mut items, videos } in rows {
        if let Some(location) = place.location.as_ref() {
            items.extend(videos.into_iter().filter_map(|video| {
                (place.known.contains(&video.file) || found.contains(&video.file))
                    .then(|| model::reply_video_item(&id, location, video.part, video.index, &video.file, video.mime))
            }));
        }
        // A row with no media must still be fed: it may be the revert's boundary.
        revert.feed(&id, Some(items), &mut groups);
    }
    groups
}

/// Reads the page at `cursor` into groups that keep no inline bytes.
async fn read(
    client: Client,
    session: SessionID,
    cursor: Option<(String, bool)>,
    boundary: Option<String>,
    place: Place,
) -> Result<Page, Error> {
    let mut revert = Revert { boundary, held: Vec::new() };
    let (messages, next) = history::page(&client, &session, cursor, None).await?;
    let (rows, head, named) = archive_rows(messages, &session.0, &place, revert.boundary.as_deref());
    // The decoded page no longer lives across the file checks, even if it
    // arrived with embedded data URIs instead of media refs.
    let found = match place.location.as_ref() {
        Some(location) => check(&client, named, location, place.local)
            .await
            .into_iter()
            .filter_map(|(file, found)| found.then_some(file))
            .collect(),
        None => HashSet::new(),
    };
    let groups = archive_groups(rows, &place, &found, &mut revert);
    Ok(Page { groups, head, revert, next, found })
}

/// Whether each of `files` exists, a few checked at a time, leaving out those the server gave no answer for.
async fn check(client: &Client, files: HashSet<String>, location: &LocationRef, local: bool) -> Vec<(String, bool)> {
    if !local {
        return check_remote(client, files, location).await;
    }
    futures_util::stream::iter(files)
        .map(|file| {
            let exists = checks::server_file_exists(client.clone(), file.clone(), location.clone(), local);
            async move { exists.await.ok().map(|found| (file, found)) }
        })
        .buffer_unordered(CHECKS)
        .filter_map(std::future::ready)
        .collect()
        .await
}

/// One full remote listing serves every requested file in its directory in this batch.
async fn check_remote(client: &Client, files: HashSet<String>, location: &LocationRef) -> Vec<(String, bool)> {
    // Index only requested names. Multiple spellings may resolve to the same target.
    type Targets = HashMap<String, Vec<String>>;
    let mut directories: HashMap<String, Targets> = HashMap::new();
    let mut answers = Vec::new();
    for file in files {
        match checks::remote_target(&file, location) {
            Some((directory, name)) => {
                directories.entry(directory).or_default().entry(name).or_default().push(file);
            }
            None => answers.push((file, false)),
        }
    }
    let listings = futures_util::stream::iter(directories)
        .map(|(directory, targets)| async move {
            let entries = checks::remote_directory(client, directory, location).await;
            (targets, entries)
        })
        .buffer_unordered(CHECKS);
    futures_util::pin_mut!(listings);
    while let Some((mut targets, entries)) = listings.next().await {
        if let Ok(entries) = entries {
            for listed in checks::file_names(&entries, location) {
                if let Some(files) = targets.remove(listed) {
                    answers.extend(files.into_iter().map(|file| (file, true)));
                    if targets.is_empty() {
                        break;
                    }
                }
            }
            answers.extend(targets.into_values().flatten().map(|file| (file, false)));
        }
    }
    answers
}

/// The videos the loaded replies of `session` name that no check has answered for.
fn unchecked(tui: &Tui, state: &State, session: &SessionID) -> HashSet<String> {
    let Some(location) = location(state, session) else { return HashSet::new() };
    let named = RefCell::new(HashSet::new());
    let ask = |file: &str, _: &LocationRef| {
        if !checks::known(tui, file) {
            named.borrow_mut().insert(file.to_owned());
        }
        false
    };
    for message in state.messages(session) {
        if let SessionMessageInfo::Assistant(reply) = message {
            model::reply_media(reply, &location, &super::mentioned(tui, &ask));
        }
    }
    named.into_inner()
}

/// Checks the videos loaded replies name that no check has answered for: a reply checks its own only while it shows.
fn check_loaded(tui: &Rc<Tui>, session: &SessionID) -> Option<TaskHandle> {
    let (named, location) = tui.data.read(|state| Some((unchecked(tui, state, session), location(state, session)?)))?;
    if named.is_empty() {
        return None;
    }
    let (client, local, session) = (tui.data.client().clone(), tui.startup.args.local, session.clone());
    let task = tui.app.spawn(
        async move { check(&client, named, &location, local).await },
        bind!(tui, |tui, _, answers| {
            let mut scans = tui.media.scans.borrow_mut();
            if let Some(scan) = scans.iter_mut().find(|scan| scan.session == session) {
                scan.check = None;
            }
            drop(scans);
            for (file, exists) in answers {
                checks::note(&tui, file, exists);
            }
            *tui.media.has_media.borrow_mut() = None;
            show(&tui, &session);
        }),
    );
    Some(task)
}

/// Takes in the page a step of the scan of `session` read, and reads the next.
fn merge(tui: &Rc<Tui>, session: &SessionID, result: Result<Page, Error>) {
    let mut scans = tui.media.scans.borrow_mut();
    let Some(scan) = scans.iter_mut().find(|scan| scan.session == *session) else { return };
    scan.task = None;
    let page = match result {
        Ok(page) => page,
        // Asking again reads on from this page.
        Err(error) => {
            let open = scan.open.take().is_some();
            drop(scans);
            if open {
                tui.toasts.error(error.tui_message());
            } else {
                log::warn!("media scan: {error}");
            }
            return show(tui, session);
        }
    };
    if scan.projection_changes(&page) {
        scan.projection = Rc::new(());
    }
    scan.groups.extend(page.groups);
    scan.head = scan.head.take().or(page.head);
    // One page at a time; replacing or pausing a scan aborts its task and removes this completion.
    scan.revert.merge(page.revert);
    if let Some(Some((token, _))) = std::mem::replace(&mut scan.next, page.next.map(Some)) {
        scan.seen.insert(token);
    }
    if scan.next.is_none() {
        scan.seen = HashSet::new();
        scan.revert.end(&mut scan.groups);
    }
    let stalled = scan.stalled();
    let waiting = scan.open.is_some();
    drop(scans);
    for file in page.found {
        checks::note(tui, file, true);
    }
    *tui.media.has_media.borrow_mut() = None;
    if stalled {
        let error = Error::MalformedResponse("media pagination repeated a cursor".into());
        if waiting {
            tui.toasts.error(error.tui_message());
        } else {
            log::warn!("media scan: {error}");
        }
    } else {
        step(tui, session);
    }
    show(tui, session);
}

/// Shows what is known of the gallery of `session`: in the viewer that follows it, or in one that waits to open.
fn show(tui: &Rc<Tui>, session: &SessionID) {
    let viewer = tui.media.viewer.borrow().clone();
    if let Some(viewer) = viewer.filter(|viewer| viewer.follows(session)) {
        let (revision, found, memo) = (tui.data.flushed_revision(), checks::found_count(tui), model::key_epoch());
        let (items, stamp) = tui.data.read(|state| {
            let scans = tui.media.scans.borrow();
            match scans.iter().find(|scan| scan.session == *session && scan.current(state)) {
                Some(scan) => {
                    let stamp = scan.stamp(revision, found, memo);
                    let items = if stamp.as_ref().is_some_and(|stamp| viewer.gallery_matches(stamp)) {
                        None
                    } else {
                        Some(scan.items(tui, state))
                    };
                    (items, stamp)
                }
                None => (Some(window(tui, state, session, usize::MAX)), None),
            }
        });
        return match items {
            Some(items) => viewer.update_items(tui, items, reading(tui, session), stamp),
            None => viewer.update_progress(tui, reading(tui, session)),
        };
    }
    let mut scans = tui.media.scans.borrow_mut();
    let Some(scan) = scans.iter_mut().find(|scan| scan.session == *session && scan.open.is_some()) else { return };
    // Another viewer or a dialog took the screen, or rich media went off: nothing waits any more.
    if tui.media.viewer_open() || tui.dialogs.is_open() || !tui.rich_media() {
        scan.open = None;
        return;
    }
    let target = scan.open.clone().flatten();
    let stalled = scan.stalled();
    drop(scans);
    if !matches!(&*tui.route(), Route::Session { id } if id == session) {
        return;
    }
    let (items, index) = model::selection(gallery(tui, session), target.as_ref());
    if index.is_none() && reading(tui, session) {
        return;
    }
    for scan in tui.media.scans.borrow_mut().iter_mut().filter(|scan| scan.session == *session) {
        scan.open = None;
    }
    if stalled && index.is_none() {
        return;
    }
    if items.is_empty() {
        return tui.toasts.show(ToastOptions::new(Variant::Info, "No media in this session"));
    }
    let index = index.unwrap_or(items.len() - 1);
    open_viewer(tui, session, items, index);
}

/// The keymap needs only existence. A staged boundary can hide a large
/// prefix of newest rows; locate it before projecting any of their media.
fn window_has_media(tui: &Tui, state: &State, session: &SessionID) -> bool {
    let boundary = boundary(state, session);
    let hidden: HashSet<_> = hidden_ids(state.pending(session), boundary.is_some()).collect();
    let (location, local) = (location(state, session), tui.startup.args.local);
    let messages = state.messages(session).iter().rev().filter(|message| !hidden.contains(message.id()));
    let complete = !state.has_more_messages(session) && !state.has_newer_messages(session);
    window_any(messages, boundary, complete, |message| message.id(), |message| {
        if model::message_has_media(message, location.as_ref(), local) {
            return true;
        }
        if let (SessionMessageInfo::Assistant(reply), Some(location)) = (message, location.as_ref()) {
            // This is the same read-only check used by the gallery. Full video
            // projection remains necessary when a tool did not establish existence.
            let found = |file: &str, _: &LocationRef| checks::found(tui, file);
            let mentioned = super::mentioned(tui, &found);
            return !model::reply_media(reply, location, &mentioned).is_empty();
        }
        false
    })
}

/// The boolean equivalent of feeding Revert newest first and keeping one
/// nonempty group. An absent boundary reveals held groups only at full EOF.
fn window_any<T>(
    messages: impl Iterator<Item = T> + Clone,
    boundary: Option<&str>,
    complete: bool,
    id: impl Fn(&T) -> &str,
    has_media: impl FnMut(T) -> bool,
) -> bool {
    let start = match boundary {
        Some(boundary) => match messages.clone().position(|message| id(&message) == boundary) {
            Some(at) => at + 1,
            None if complete => 0,
            None => return false,
        },
        None => 0,
    };
    messages.skip(start).any(has_media)
}

/// The media of the loaded messages of `session`, as far as `limit` messages with some from the newest.
fn window(tui: &Tui, state: &State, session: &SessionID, limit: usize) -> Vec<MediaItem> {
    let boundary = boundary(state, session);
    let hidden = hidden_ids(state.pending(session), boundary.is_some()).collect();
    let mut revert = Revert { boundary: boundary.map(str::to_owned), held: Vec::new() };
    let mut kept = Vec::new();
    for (id, items) in loaded(tui, state, session, &hidden) {
        revert.feed(id, Some(items), &mut kept);
        if kept.len() == limit {
            break;
        }
    }
    if !state.has_more_messages(session) && !state.has_newer_messages(session) {
        revert.end(&mut kept);
    }
    kept.into_iter().rev().flat_map(|(_, items)| items.unwrap_or_default()).collect()
}

/// The media of each loaded message of `session` the transcript shows, newest first.
fn loaded<'a>(
    tui: &'a Tui,
    state: &'a State,
    session: &SessionID,
    hidden: &'a HashSet<&'a str>,
) -> impl Iterator<Item = (&'a str, Vec<MediaItem>)> + 'a {
    let (location, local) = (location(state, session), tui.startup.args.local);
    let messages = state.messages(session).iter().rev().filter(move |message| !hidden.contains(message.id()));
    messages.map(move |message| {
        let mut items = model::message_media(message, location.as_ref(), local);
        if let (SessionMessageInfo::Assistant(reply), Some(location)) = (message, location.as_ref()) {
            let found = |file: &str, _: &LocationRef| checks::found(tui, file);
            let mentioned = super::mentioned(tui, &found);
            items.extend(model::reply_media(reply, location, &mentioned));
        }
        (message.id(), items)
    })
}

/// The prompts waiting in the inbox the transcript hides: the queued ones, or all while a revert is staged.
fn hidden_ids(pending: &[SessionInboxInfo], staged: bool) -> impl Iterator<Item = &str> {
    pending.iter().filter_map(move |item| {
        if staged { Some(item.id()) } else { queued::user(item).map(|user| user.id.as_str()) }
    })
}

fn boundary<'a>(state: &'a State, session: &SessionID) -> Option<&'a str> {
    state.session(session)?.revert.as_ref().map(|revert| revert.message_id.as_str())
}

fn location(state: &State, session: &SessionID) -> Option<LocationRef> {
    state.session(session).map(|info| LocationRef { directory: info.location.directory.clone(), workspace_id: None })
}

#[cfg(test)]
mod tests {
    use super::super::model::{MediaItem, MediaKind, viewer_media};

    #[test]
    fn media_page_projection_certificate_changes_only_on_possible_item_changes() {
        use super::*;

        let mut scan = Scan {
            session: SessionID("ses".into()),
            projection: Rc::new(()),
            boundary: None,
            incarnation: 1,
            groups: Vec::new(),
            head: Some("newest".into()),
            revert: Revert::default(),
            next: Some(Some(("cursor".into(), false))),
            seen: HashSet::new(),
            task: None,
            check: None,
            open: None,
        };
        let page = || Page {
            groups: Vec::new(),
            head: Some("older".into()),
            revert: Revert::default(),
            next: Some(("next".into(), false)),
            found: HashSet::new(),
        };
        assert!(!scan.projection_changes(&page()));
        let stamp = scan.stamp(Some(3), 2, Some(1)).unwrap();
        assert!(stamp.matches(&scan.stamp(Some(3), 2, Some(1)).unwrap()));
        assert!(!stamp.matches(&scan.stamp(Some(4), 2, Some(1)).unwrap()));
        assert!(!stamp.matches(&scan.stamp(Some(3), 3, Some(1)).unwrap()));
        assert!(!stamp.matches(&scan.stamp(Some(3), 2, Some(2)).unwrap()));
        assert!(scan.stamp(Some(3), 2, None).is_none());
        assert!(scan.stamp(Some(3), 2, Some(u64::MAX)).is_none());
        assert!(scan.stamp(None, 2, Some(1)).is_none());
        assert!(scan.stamp(Some(u64::MAX), 2, Some(1)).is_none());
        assert!(scan.stamp(Some(3), usize::MAX, Some(1)).is_none());
        let mut changed = page();
        changed.groups.push(("older".into(), Some(vec![image("a")])));
        assert!(scan.projection_changes(&changed));
        let mut held = page();
        held.revert.held.push(("older".into(), Some(vec![image("b")])));
        assert!(scan.projection_changes(&held));
        let mut boundary = page();
        boundary.revert.boundary = Some("later".into());
        assert!(scan.projection_changes(&boundary));
        let mut eof = page();
        eof.next = None;
        assert!(scan.projection_changes(&eof));
        scan.head = None;
        assert!(scan.projection_changes(&page()));
        scan.projection = Rc::new(());
        assert!(!stamp.matches(&scan.stamp(Some(3), 2, Some(1)).unwrap()));
    }

    #[test]
    fn gallery_hides_only_queued_users_unless_a_revert_is_staged() {
        use opencode_api::generated::SessionInboxInfo;
        use serde_json::json;

        let user = |id: &str, delivery: &str| {
            serde_json::from_value::<SessionInboxInfo>(json!({
                "type": "user", "id": id, "delivery": delivery,
                "sessionID": "session", "time": { "created": 1 }, "payload": { "text": "hello" },
            })).unwrap()
        };
        let synthetic = serde_json::from_value::<SessionInboxInfo>(json!({
            "type": "synthetic", "id": "synthetic", "delivery": "queue",
            "sessionID": "session", "time": { "created": 1 }, "payload": { "text": "generated" },
        })).unwrap();
        assert!(matches!(synthetic, SessionInboxInfo::Synthetic(_)));
        let pending = [user("queued", "queue"), user("steered", "steer"), synthetic];
        assert_eq!(super::hidden_ids(&pending, false).collect::<Vec<_>>(), ["queued"]);
        assert_eq!(super::hidden_ids(&pending, true).collect::<Vec<_>>(), ["queued", "steered", "synthetic"]);
    }

    #[test]
    fn existence_matches_the_window_revert_and_hidden_rows() {
        // Newest first; duplicate IDs are intentional. A hidden boundary is
        // not part of the visible window and must follow the absent rule.
        let ids = ["new", "dup", "boundary", "dup", "old"];
        for media in 0..(1 << ids.len()) {
            for hidden in 0..(1 << ids.len()) {
                let rows: Vec<_> = ids.iter().enumerate()
                    .filter(|(index, _)| hidden & (1 << index) == 0)
                    .map(|(index, id)| (*id, media & (1 << index) != 0))
                    .collect();
                for boundary in [None, Some("new"), Some("dup"), Some("boundary"), Some("old"), Some("missing")] {
                    for complete in [false, true] {
                        let mut revert = super::Revert { boundary: boundary.map(str::to_owned), held: Vec::new() };
                        let mut kept = Vec::new();
                        for (id, has_media) in &rows {
                            revert.feed(id, Some(if *has_media { vec![image(id)] } else { Vec::new() }), &mut kept);
                            if kept.len() == 1 { break; }
                        }
                        if complete { revert.end(&mut kept); }
                        let actual = super::window_any(rows.iter(), boundary, complete, |row| row.0, |row| row.1);
                        assert_eq!(actual, !kept.is_empty(), "{rows:?} {boundary:?} {complete}");
                    }
                }
            }
        }
    }

    fn image(id: &str) -> MediaItem {
        let kind = MediaKind::Image;
        MediaItem {
            id: id.into(),
            kind,
            mime: "image/png".into(),
            uri: id.into(),
            name: None,
            path: None,
            source: None,
            location: None,
        }
    }

    /// The loaded messages keep their place among the groups: one the scan met without media, which has some now, stays
    /// after them, and a waiting prompt comes last.
    #[test]
    fn the_window_keeps_its_place_among_the_groups() {
        let live = |id: &'static str| (id, vec![image(id)]);
        let groups = [("msg_1".to_owned(), Some(vec![image("msg_1")]))];
        let live = vec![live("msg_4"), live("msg_3")];
        let loaded = live.iter().map(|(id, _)| *id).collect();
        let items = super::arrange(&groups, Some("msg_3"), None, vec![vec![image("row")]], live, &loaded);
        assert_eq!(items.into_iter().map(|item| item.id).collect::<Vec<_>>(), ["msg_1", "msg_3", "msg_4", "row"]);
    }

    #[test]
    fn archived_projection_keeps_first_video_mentions_and_empty_revert_boundary() {
        use opencode_api::generated::{
            LocationRef, SessionMessageAssistant, SessionMessageAssistantContentItem, SessionMessageAssistantText,
            SessionMessageInfo, SessionMessageUser,
        };
        use std::collections::HashSet;
        let make = |id: &str, texts: &[&str], complete: bool| {
            let mut assistant = SessionMessageAssistant {
                id: id.into(),
                content: texts
                    .iter()
                    .map(|text| {
                        SessionMessageAssistantContentItem::Text(SessionMessageAssistantText {
                            text: (*text).to_owned(),
                            ..Default::default()
                        })
                    })
                    .collect(),
                ..Default::default()
            };
            assistant.time.completed = complete.then_some(2.0);
            SessionMessageInfo::Assistant(assistant)
        };
        let messages = vec![
            make("new", &["/work/a.mp4 /work/b.mov", "/work/a.mp4 /work/c.m4v"], true),
            SessionMessageInfo::User(SessionMessageUser { id: "boundary".into(), ..Default::default() }),
            make("older", &["/work/b.mov /work/c.m4v"], true),
            make("unfinished", &["/work/ignored.mp4"], false),
        ];
        for boundary in [None, Some("boundary"), Some("missing"), Some("new")] {
            let place = super::Place {
                location: Some(LocationRef { directory: "/work".into(), workspace_id: None }),
                local: true,
                home: None,
                known: HashSet::from(["/work/a.mp4".to_owned()]),
            };
            let found = HashSet::from(["/work/b.mov".to_owned()]);
            let location = place.location.as_ref().unwrap();
            let exists = |file: &str, _: &LocationRef| place.known.contains(file) || found.contains(file);
            let mentioned = super::model::Mentioned { home: None, exists: &exists };
            let mut previous = super::Revert { boundary: boundary.map(str::to_owned), held: Vec::new() };
            let mut expected = Vec::new();
            for message in &messages {
                let mut items = super::model::archived_message_media(message, Some(location), true, "ses_archive");
                if let SessionMessageInfo::Assistant(reply) = message {
                    items.extend(super::model::reply_media(reply, location, &mentioned));
                }
                previous.feed(message.id(), Some(items), &mut expected);
            }
            let (rows, head, named) = super::archive_rows(messages.clone(), "ses_archive", &place, boundary);
            assert_eq!(head.as_deref(), Some("new"));
            assert_eq!(named, HashSet::from(["/work/b.mov".to_owned(), "/work/c.m4v".to_owned()]));
            let mut projected = super::Revert { boundary: boundary.map(str::to_owned), held: Vec::new() };
            let groups = super::archive_groups(rows, &place, &found, &mut projected);
            assert_eq!(groups, expected);
            assert_eq!(projected.boundary, previous.boundary);
            assert_eq!(projected.held, previous.held);
        }
    }

    /// An inline image and the compact item of its bytes on an unloaded page are one file.
    #[test]
    fn an_image_is_one_file_loaded_or_not() {
        let inline = MediaItem { uri: "data:image/png;base64,iVBORw0KGgo=".into(), ..image("msg_1:file:0") };
        let compact = MediaItem {
            id: "msg_2:file:0".into(),
            uri: super::model::archived_uri("ses:a", &inline.uri).unwrap(),
            ..inline.clone()
        };
        assert_eq!(viewer_media(&[inline, compact], None).0.len(), 1);
    }

    #[test]
    fn gallery_selection_distinguishes_waiting_from_last_and_public_fallback() {
        let first = image("a");
        let last = image("b");
        let duplicate = MediaItem { id: "later".into(), ..first.clone() };
        let files = [first.clone(), last.clone(), duplicate.clone()];
        let missing = image("c");
        let (items, index) = super::model::selection(files.to_vec(), Some(&duplicate));
        assert_eq!(items, [first, last]);
        assert_eq!(index, Some(0));
        assert_eq!(super::model::selection(files.to_vec(), None).1, Some(1));
        assert_eq!(super::model::selection(files.to_vec(), Some(&missing)).1, None);
        assert_eq!(viewer_media(&files, Some(&missing)).1, 0);
        assert_eq!(super::model::selection(Vec::new(), None).1, None);
    }

    #[tokio::test]
    async fn remote_gallery_checks_share_a_listing_per_directory() {
        use std::collections::{BTreeMap, HashSet};
        use std::sync::{Arc, Mutex};

        use opencode_api::client::Client;
        use opencode_api::generated::LocationRef;
        use opencode_api::transport::{BoxFuture, Request, Response, Transport};
        use serde_json::json;

        #[derive(Default)]
        struct Backend(Mutex<Vec<String>>);
        impl Transport for Backend {
            fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
                Box::pin(async move {
                    assert_eq!(request.url.path(), "/api/fs/list");
                    let relative = request
                        .url
                        .query_pairs()
                        .find_map(|(key, value)| (key == "path").then(|| value.into_owned()))
                        .unwrap();
                    self.0.lock().unwrap().push(relative.clone());
                    let files = match relative.as_str() {
                        "clips" => (0..64)
                            .map(|i| json!({"path": format!("clips/{i}.mp4"), "type": "file"}))
                            .chain([json!({"path":"clips/directory.mp4", "type":"directory"})])
                            .collect::<Vec<_>>(),
                        "other" => vec![json!({"path":"other/0.mp4","type":"file"})],
                        "sparse" => std::iter::once(json!({"path":"sparse/wanted.mp4","type":"file"}))
                            .chain((0..8192).map(|i| json!({"path":format!("sparse/{i}.log"), "type":"file"})))
                            .collect(),
                        "gone" => {
                            let payload = json!({"_tag":"FileNotFoundError","path":"gone","message":"removed"});
                            return Ok(reply(404, payload));
                        }
                        "offline" => return Err("fixture connection failed".into()),
                        unexpected => panic!("unexpected listing: {unexpected}"),
                    };
                    Ok(reply(200, json!({"location":{"directory":"/work"},"data":files})))
                })
            }
        }

        fn reply(status: u16, payload: serde_json::Value) -> Response {
            let bytes = serde_json::to_vec(&payload).unwrap();
            Response {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Box::pin(futures_util::stream::once(async move { Ok(bytes.into()) })),
            }
        }

        let server = Arc::new(Backend::default());
        let client = Client::with_transport("http://localhost:4096", server.clone()).unwrap();
        let place = LocationRef { directory: "/work".into(), workspace_id: None };
        let mut expected: BTreeMap<String, bool> = (0..64).map(|i| (format!("/work/clips/{i}.mp4"), true)).collect();
        expected.extend([
            ("/work/clips/missing.mp4".into(), false),
            ("/work/clips/directory.mp4".into(), false),
            ("/work/other/0.mp4".into(), true),
            ("/work/other/1.mp4".into(), false),
            ("/work/sparse/wanted.mp4".into(), true),
            ("/work/sparse/./wanted.mp4".into(), true),
            ("/work/gone/1.mp4".into(), false),
            ("/work/gone/2.mp4".into(), false),
            ("/somewhere-else/outside.mp4".into(), false),
        ]);
        let mut files: HashSet<_> = expected.keys().cloned().collect();
        files.extend(["/work/offline/a.mp4".into(), "/work/offline/b.mp4".into()]);

        let answers: BTreeMap<_, _> = super::check(&client, files, &place, false).await.into_iter().collect();
        assert_eq!(answers, expected);
        let mut requests = server.0.lock().unwrap().clone();
        requests.sort();
        assert_eq!(requests, ["clips", "gone", "offline", "other", "sparse"]);

        let local = opencode_util::temp::tempdir().unwrap();
        let present = local.path().join("present.mp4");
        let absent = local.path().join("absent.mp4");
        std::fs::write(&present, []).unwrap();
        let local_names = [present, absent].map(|file| file.to_str().unwrap().to_owned());
        let answers: BTreeMap<_, _> =
            super::check(&client, local_names.clone().into_iter().collect(), &place, true).await.into_iter().collect();
        assert_eq!(answers, local_names.into_iter().zip([true, false]).collect());
        assert_eq!(server.0.lock().unwrap().len(), 5);
    }

    /// A staged revert hides its message and those fed before it, by position: `msg_5` sorts after `msg_1` and stays.
    #[test]
    fn a_revert_hides_by_position() {
        for (boundary, end, shown) in
            [("msg_1", false, &["msg_5"][..]), ("gone", false, &[]), ("gone", true, &["msg_9", "msg_1", "msg_5"])]
        {
            let (mut revert, mut kept) =
                (super::Revert { boundary: Some(boundary.into()), held: Vec::new() }, Vec::new());
            ["msg_9", "msg_1", "msg_5"].iter().for_each(|id| revert.feed(id, None, &mut kept));
            if end {
                revert.end(&mut kept);
            }
            assert_eq!(kept.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), shown);
        }
    }
}
