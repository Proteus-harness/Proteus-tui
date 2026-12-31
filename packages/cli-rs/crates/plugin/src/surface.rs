//! Owns the widgets, memo entries and content of a mounted plugin surface. Reopening the same key creates a new
//! generation; work from the old one cannot update it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use opencode_plugin_abi::v2::{self, ContentRef, Node, Source};
use opencode_plugin_abi::{self as abi};
use opencode_ui::theme::Theme;
use opentui::keymap::Disposer;
use opentui::prelude::*;

use crate::canvas;
use crate::image::Picture;
use crate::interact::{self, Owner};
use crate::limits;
use crate::node::{Act, abi_mode};
use crate::reconcile::{Env, Measure, Measures, Refused, Tree, measure};
use crate::{Claimed, Host, SlotInput, behave, slot};

/// Runs a view or a canvas draw as one call of the plugin, named for its report, for the mount `Owner` stands for:
/// `false` when it panicked, which fails the plugin.
pub(crate) type Call = Rc<dyn Fn(&'static str, &dyn Host, &Rc<Owner>, &mut dyn FnMut(&dyn abi::Read)) -> bool>;

/// What a mount routes of the input: its plugin, its handler, the layers each mount registers, and whether it is a
/// panel, whose view gets [`v2::SurfaceInput::panel`].
pub(crate) struct Input {
    pub plugin: String,
    pub deliver: Option<interact::Deliver>,
    pub layers: Vec<abi::interact::Layer>,
    pub panel: bool,
    /// Requests mount and unmount events for the surface handler.
    pub mounts: bool,
    /// The activation's own input owner, which hears the mount events: what they ask for is the plugin's, and ends
    /// with the activation.
    pub activation: Rc<Owner>,
}
/// Adds what `from` says changed to `into`.
fn merge(into: &mut abi::Changed, from: &abi::Changed) {
    into.all |= from.all;
    into.local |= from.local;
    into.size |= from.size;
    into.woken |= from.woken;
    into.sessions.extend(from.sessions.iter().cloned());
    into.lists.extend(from.lists.iter().cloned());
    into.messages.extend(from.messages.iter().cloned());
    into.locations.extend(from.locations.iter().cloned());
}

/// Fails the plugin with the error.
pub(crate) type Fail = Rc<dyn Fn(String)>;
/// A route's commands, bound to one mount: what they ask for ends with the mount.
pub(crate) type Commands = Rc<dyn Fn(&Weak<()>) -> Vec<opencode_ui::keymap::TuiCommand>>;

/// The content handles of every mount: a handle is never given twice, so one a closed mount gave names nothing in
/// another, also one opened again under the same key.
static CONTENT: AtomicU64 = AtomicU64::new(1);

/// Stage content on this view. Surface and claim mounts draw from the same handle sequence.
pub(crate) fn give_content(given: &RefCell<ContentMap>, bytes: Vec<u8>) -> ContentRef {
    let handle = ContentRef(CONTENT.fetch_add(1, Ordering::Relaxed));
    drop(given.borrow_mut().insert(handle, Arc::from(bytes)));
    handle
}

/// A new generation for each surface and claimed-part mount.
pub(crate) fn generation() -> u64 {
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// A surface as the host mounts it: its name, where it shows, and whether its view reads the palette.
#[derive(Clone)]
pub(crate) struct Place {
    pub name: String,
    pub at: v2::Place,
    pub palette: bool,
    /// What its `layout` call is told about.
    pub notify: Vec<v2::Notify>,
}

/// Built-in callbacks shared by the mounts of this surface. Both run through the owner's call boundary.
pub(crate) struct Renderer {
    pub view: v2::ViewFn,
    pub draw: Option<v2::DrawFn>,
    pub call: Call,
}

/// What the mounts of 2.0 surfaces hold now, counted per thread and per plugin outside any mount.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ledger {
    pub mounts: i64,
    pub content: i64,
    pub content_bytes: i64,
    pub memo_entries: i64,
}

thread_local! {
    static LEDGER: RefCell<HashMap<Rc<str>, Ledger>> = RefCell::default();
    static ADOPTED: Cell<u64> = const { Cell::new(0) };
}

/// How many trees the mounts on this thread adopted, a keep of a root that is taken as it is not counted: a view's
/// tree that equals the last costs the host no reconcile work, but is adopted.
pub fn adopted() -> u64 {
    ADOPTED.get()
}

/// What the mounts of every plugin hold on this thread now.
pub fn ledger() -> Ledger {
    LEDGER.with(|ledgers| {
        ledgers.borrow().values().fold(Ledger::default(), |sum, ledger| Ledger {
            mounts: sum.mounts + ledger.mounts,
            content: sum.content + ledger.content,
            content_bytes: sum.content_bytes + ledger.content_bytes,
            memo_entries: sum.memo_entries + ledger.memo_entries,
        })
    })
}

/// Resources held by this plugin’s mounts on the current thread.
pub fn ledger_of(plugin: &str) -> Ledger {
    LEDGER.with(|ledgers| ledgers.borrow().get(plugin).copied().unwrap_or_default())
}

/// How many plugins the ledger holds a row for: one that holds nothing has none.
pub fn ledger_rows() -> usize {
    LEDGER.with(|ledgers| ledgers.borrow().len())
}

fn book(plugin: &Rc<str>, f: impl FnOnce(&mut Ledger)) {
    LEDGER.with(|ledgers| {
        let mut ledgers = ledgers.borrow_mut();
        let ledger = match ledgers.get_mut(plugin) {
            Some(ledger) => ledger,
            None => ledgers.entry(plugin.clone()).or_default(),
        };
        f(ledger);
        if *ledger == Ledger::default() {
            ledgers.remove(plugin);
        }
    });
}

/// One mount of a surface.
pub(crate) struct Surface {
    pub(crate) root: View,
    pub(crate) app: App,
    owner: Weak<dyn Host>,
    /// The plugin's ID, which its canvases' lists are charged to.
    plugin: Rc<str>,
    renderer: Rc<Renderer>,
    /// How its canvases call the surface's draw.
    drawer: std::cell::OnceCell<Rc<canvas::Drawer>>,
    fail: Fail,
    /// The slot it renders in; empty for a route.
    path: String,
    slot_input: RefCell<SlotInput>,
    /// The slot it renders into, if it is a slot's, which the slots its view nests mount inside.
    within: Option<crate::WeakSlot>,
    palette: bool,
    pub(crate) id: v2::MountId,
    /// The plugin's `layout` and scroll handler, what `layout` is told about, and what the behaviors hold.
    pub(crate) calls: behave::Calls,
    pub(crate) notify: Vec<v2::Notify>,
    pub(crate) behave: RefCell<behave::State>,
    this: RefCell<Weak<Surface>>,
    /// Lives as long as the mount; what its route's commands asked for checks it before it arrives.
    alive: Rc<()>,
    /// A route's surface fills the page; a slot's takes its node's layout, as a render claim's root does.
    fills: bool,
    /// The layout a slot's root took last.
    layout: Cell<Option<abi::Layout>>,
    /// The size the last view was given, and how many views in a row a change of it called.
    seen: Cell<(u16, u16)>,
    /// A solve has laid its root out.
    laid: Cell<bool>,
    resized: Cell<u8>,
    /// A view for the room the solve gave the root waits for the behaviors, which call it in the same frame, after
    /// the solve that gave it ([`behave`]): the first frame after a resize shows the view of the new size.
    sized: Cell<bool>,
    pub(crate) state: RefCell<State>,
    watch: RefCell<Option<Disposer>>,
    /// The host's [`Host::local_revision`] when the view last ran.
    revision: Cell<Option<u64>>,
    /// The input the view last got, refilled for the next.
    viewed: RefCell<v2::SurfaceInput>,
    /// A view waits for the next frame's rows, with what changed for it ([`Surface::draw_next_frame`]).
    deferred: RefCell<Option<abi::Changed>>,
    images: Pictures,
    /// A panel or an overlay before its first layout: it draws first as that layout gives it its room, so a change
    /// before it draws nothing (it would draw at a size and a showing the panel does not have yet).
    pending: Cell<bool>,
    input: Rc<Input>,
    /// What the mount holds of the input; it ends with the mount.
    holder: RefCell<Option<Rc<Owner>>>,
    /// The node that had the focus as a remount began ([`crate::behave::remount`]), which detaches the mount's tree
    /// and so drops the focus before the mount ends.
    remounted: RefCell<Option<String>>,
    /// Times the host's own work for the mount's nodes, as the plugin's host time.
    host_time: HostTime,
    /// What the user typed into the fields over the values the tree gave, which the next adopted tree shows where it
    /// gives the same values: the mount this one replaces in place handed it (a registration reload of a dialog
    /// surface), or this mount's tree was wiped (its activation ended before that reload remounts it).
    handed: RefCell<crate::reconcile::Drafts>,
}

/// The decoded bytes of an image source: held by the mount, or by the job decoding it, by its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Charge {
    Held(u64),
    Job(u64),
}

thread_local! {
    /// The image jobs started on this thread, which number the next.
    static JOB: Cell<u64> = const { Cell::new(0) };
}

/// Runs the host's own work for a plugin's nodes, timed as its host time.
pub(crate) type HostTime = Rc<dyn Fn(&mut dyn FnMut())>;

/// An image's source: content by its handle, inline bytes by their hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ImageKey {
    Content(ContentRef),
    Text(u64),
}

impl ImageKey {
    pub(crate) fn of(source: &Source) -> Option<ImageKey> {
        match source {
            Source::Content(handle) => Some(ImageKey::Content(*handle)),
            Source::Text(text) => {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                text.hash(&mut hasher);
                Some(ImageKey::Text(hasher.finish()))
            }
            Source::PartOutput(_) => None,
        }
    }
}

thread_local! {
    /// The decoded pictures each plugin's mounts hold on this thread.
    static PICTURES: RefCell<HashMap<Rc<str>, usize>> = RefCell::default();
}

/// The decoded pictures the mounts of `plugin` hold on this thread now, surfaces' and claimed parts' alike: the
/// images themselves, beside the bytes [`limits`] charges for them.
pub fn pictures(plugin: &str) -> usize {
    PICTURES.with_borrow(|pictures| pictures.get(plugin).copied().unwrap_or(0))
}

fn count_pictures(plugin: &Rc<str>, by: isize) {
    if by == 0 {
        return;
    }
    PICTURES.with_borrow_mut(|pictures| {
        let count = pictures.entry(plugin.clone()).or_default();
        *count = count.saturating_add_signed(by);
        if *count == 0 {
            pictures.remove(plugin);
        }
    });
}

/// A mount that shows images: a surface's, or a claimed part's, which share one way to admit, decode, hold and give
/// them back.
pub(crate) trait Shows {
    fn pictures(&self) -> &Pictures;
    fn host_time(&self) -> &HostTime;
    /// Shows `image`, or nothing, in every image node of `key`'s source, in place of the picture it kept meanwhile.
    fn show(&self, key: ImageKey, image: Option<&opentui::native::Image>);
}

/// The pictures a mount holds: each image source's, admitted and decoded once however many nodes show it, and the
/// decoded bytes it charges to the plugin, or the job that holds them until it is done.
pub(crate) struct Pictures {
    plugin: Rc<str>,
    held: RefCell<HashMap<ImageKey, (Picture, Charge)>>,
    /// The image sources an adoption admitted: a refused one gives them back.
    attempt: RefCell<Vec<ImageKey>>,
}

impl Pictures {
    pub(crate) fn new(plugin: Rc<str>) -> Self {
        Self { plugin, held: RefCell::default(), attempt: RefCell::default() }
    }

    /// The picture of `source`, admitted and its decode started the first time, with the bytes `held` names a handle's
    /// content by; `mount` shows it once it decodes.
    pub(crate) fn of(
        &self,
        app: &App,
        source: &Source,
        held: impl FnOnce(&ContentRef) -> Option<Arc<[u8]>>,
        mount: Weak<dyn Shows>,
    ) -> Picture {
        let Some(key) = ImageKey::of(source) else { return Picture::Pending };
        if let Some((picture, _)) = self.held.borrow().get(&key) {
            return picture.clone();
        }
        let bytes: Arc<[u8]> = match source {
            Source::Content(handle) => match held(handle) {
                Some(bytes) => bytes,
                None => return Picture::Pending,
            },
            Source::Text(text) => Arc::from(text.as_bytes()),
            Source::PartOutput(_) => return Picture::Pending,
        };
        self.admit(app, key, bytes, mount)
    }

    /// Admits the image of `bytes` under `key` by its header: within the bytes and the width and height of one image,
    /// and the decoded bytes the plugin and all plugins may hold, which its job reserves. An admitted image decodes on
    /// a worker; bytes that are no image show nothing, as before.
    fn admit(&self, app: &App, key: ImageKey, bytes: Arc<[u8]>, mount: Weak<dyn Shows>) -> Picture {
        self.attempt.borrow_mut().push(key);
        let limits = limits::get();
        // Past one image's bytes it is over, image or not.
        if bytes.len() as u64 > limits.image_bytes {
            self.put(key, (Picture::Over, Charge::Held(0)));
            return Picture::Over;
        }
        let Some((width, height)) = crate::image::size(&bytes) else {
            log::warn!("an image node's bytes are not a PNG, GIF, JPEG or WebP image");
            self.put(key, (Picture::Pending, Charge::Held(0)));
            return Picture::Pending;
        };
        let decoded = (u64::from(width) * u64::from(height)).saturating_mul(4);
        let admitted = u64::from(width.max(height)) <= limits.image_side
            && limits::charge(&self.plugin, limits::Kind::Images, decoded);
        if !admitted {
            log::warn!(
                "an image node of {width}x{height} pixels in {} bytes is past what the host decodes",
                bytes.len()
            );
            self.put(key, (Picture::Over, Charge::Held(0)));
            return Picture::Over;
        }
        let job = JOB.with(|job| job.replace(job.get() + 1));
        self.put(key, (Picture::Decoding(width, height), Charge::Job(job)));
        crate::reconcile::count_decoded();
        let reserved = crate::image::Reservation::new(self.plugin.clone(), decoded);
        crate::image::submit(
            app,
            job,
            &self.plugin,
            (bytes, (width, height)),
            reserved,
            move |app, pixels, reserved| {
                if let Some(mount) = mount.upgrade() {
                    decoded_into(&*mount, app, key, job, pixels, reserved);
                }
            },
        );
        Picture::Decoding(width, height)
    }

    /// The sources admitted since the last time this was asked: a refused adoption gives them back.
    pub(crate) fn take_attempt(&self) -> Vec<ImageKey> {
        std::mem::take(&mut *self.attempt.borrow_mut())
    }

    /// Holds `entry` for `key`, counting the decoded pictures the plugin holds.
    fn put(&self, key: ImageKey, entry: (Picture, Charge)) {
        let ready = matches!(entry.0, Picture::Ready(_));
        let old = self.held.borrow_mut().insert(key, entry);
        count_pictures(&self.plugin, isize::from(ready) - isize::from(old.is_some_and(|(old, _)| old.is_ready())));
    }

    /// Drops the picture of `key`, if the mount holds one, and gives back what it charged; a job gives back its own.
    pub(crate) fn release(&self, key: ImageKey) {
        let held = self.held.borrow_mut().remove(&key);
        if let Some((picture, charge)) = held {
            count_pictures(&self.plugin, -isize::from(picture.is_ready()));
            self.release_charge(charge);
        }
    }

    /// Drops every picture the mount holds and gives back what they charged; a job gives back its own.
    pub(crate) fn release_all(&self) {
        let held = self.held.borrow_mut().drain().map(|(_, held)| held).collect::<Vec<_>>();
        for (picture, charge) in held {
            count_pictures(&self.plugin, -isize::from(picture.is_ready()));
            self.release_charge(charge);
        }
    }

    /// Drops the pictures of inline images `tree` no longer shows: nothing can name them again but their bytes.
    pub(crate) fn keep_shown(&self, tree: &Tree) {
        // With no pictures held, walking the mounted tree cannot discard any picture or charge.
        if self.held.borrow().is_empty() {
            return;
        }
        let mut shown = HashSet::new();
        tree.each_image(&mut |source, _| shown.extend(ImageKey::of(source)));
        let gone: Vec<ImageKey> = self
            .held
            .borrow()
            .keys()
            .filter(|key| matches!(key, ImageKey::Text(_)) && !shown.contains(*key))
            .copied()
            .collect();
        gone.into_iter().for_each(|key| self.release(key));
    }

    fn release_charge(&self, charge: Charge) {
        if let Charge::Held(bytes) = charge {
            limits::release(&self.plugin, limits::Kind::Images, bytes);
        }
    }
}

/// Job `job` decoded the image of `key` for `mount`: the host copies its pixels into the app's context, as host time,
/// shows it in every image node of the source, and holds what the job reserved. One the mount released meanwhile, or
/// that did not decode, is dropped, and the job gives back what it reserved.
fn decoded_into(
    mount: &dyn Shows,
    app: &App,
    key: ImageKey,
    job: u64,
    pixels: Option<crate::image::Pixels>,
    reserved: &mut crate::image::Reservation,
) {
    let pictures = mount.pictures();
    if pictures.held.borrow().get(&key).is_none_or(|(_, charge)| *charge != Charge::Job(job)) {
        return;
    }
    let mut image = None;
    (mount.host_time())(&mut || {
        image = pixels.as_ref().and_then(|pixels| {
            let context = app.session().context();
            opentui::native::Image::from_rgba(context, pixels.width, pixels.height, &pixels.rgba)
                .map_err(|error| log::warn!("an image node does not decode: {error}"))
                .ok()
        });
    });
    let Some(image) = image else {
        log::warn!("an image node's bytes do not decode");
        pictures.put(key, (Picture::Pending, Charge::Held(0)));
        // A node that kept its previous picture while this one decoded shows nothing now.
        mount.show(key, None);
        app.request_redraw();
        return;
    };
    pictures.put(key, (Picture::Ready(image.clone()), Charge::Held(reserved.take())));
    mount.show(key, Some(&image));
    app.request_redraw();
}

/// What one call of the view returned and asked for; the host takes it only with its tree.
struct Called {
    node: Node,
    staged: ContentMap,
    memo: v2::Memo,
}

pub(crate) type ContentMap = HashMap<ContentRef, Arc<[u8]>>;

#[derive(Default)]
pub(crate) struct State {
    pub(crate) tree: Tree,
    memo: v2::Memo,
    /// The memo entries charged to this mount, including while the view borrows its table.
    booked: i64,
    content: MountContent,
    /// The last accepted tree, keeps as they came.
    last: Option<Vec<Node>>,
    /// The last tree was refused, so the next view builds whole.
    refused: bool,
    palette: Option<(Theme, v2::Palette)>,
}

impl Surface {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: &dyn Host,
        owner: Weak<dyn Host>,
        plugin: Rc<str>,
        surface: &Place,
        (key, path): (&str, &str),
        (slot_input, within): (&SlotInput, Option<crate::WeakSlot>),
        alive: Rc<()>,
        renderer: Rc<Renderer>,
        fail: Fail,
        calls: behave::Calls,
        input: Rc<Input>,
        host_time: HostTime,
    ) -> Rc<Self> {
        let id = v2::MountId { surface: surface.name.clone(), key: key.to_owned(), generation: generation() };
        // A dialog's body is as high as its view lays it out, as a slot's root, in the room the dialog frame gives.
        let fills = path.is_empty() && !matches!(surface.at, v2::Place::Dialog(_));
        let root = match fills {
            true => View::new(host.app()).column().width(Length::percent(100.0)).height(Length::percent(100.0)),
            false => View::new(host.app()).column().shrink(0.0).visible(false),
        };
        let mounted = Rc::new(Self {
            root,
            app: host.app().clone(),
            calls,
            notify: surface.notify.clone(),
            behave: RefCell::default(),
            this: RefCell::default(),
            owner: owner.clone(),
            images: Pictures::new(plugin.clone()),
            plugin,
            renderer,
            drawer: std::cell::OnceCell::new(),
            fail,
            path: path.to_owned(),
            slot_input: RefCell::new(slot_input.clone()),
            within,
            palette: surface.palette,
            id,
            alive,
            fills,
            layout: Cell::new(None),
            seen: Cell::new((0, 0)),
            laid: Cell::new(false),
            resized: Cell::new(0),
            sized: Cell::new(false),
            state: RefCell::default(),
            watch: RefCell::new(None),
            revision: Cell::new(host.local_revision()),
            viewed: RefCell::default(),
            deferred: RefCell::new(None),
            pending: Cell::new(matches!(surface.at, v2::Place::Panel(_) | v2::Place::Overlay(_))),
            input: input.clone(),
            holder: RefCell::new(None),
            remounted: RefCell::new(None),
            host_time,
            handed: RefCell::default(),
        });
        book(&mounted.plugin, |ledger| ledger.mounts += 1);
        if mounted.renderer.draw.is_some() {
            let (weak, fail) = (Rc::downgrade(&mounted), mounted.fail.clone());
            let drawer = canvas::Drawer {
                owner: mounted.plugin.clone(),
                draw: Box::new(move |id, frame| weak.upgrade()?.draw_canvas(id, frame)),
                fail: Box::new(move |error| fail(error)),
            };
            let _ = mounted.drawer.set(Rc::new(drawer));
        }
        *mounted.this.borrow_mut() = Rc::downgrade(&mounted);
        behave::attach(host.app(), &mounted);
        // Its input: a node's widget is found in the tree of the moment, so one built again is found too.
        let found = Rc::downgrade(&mounted);
        let lookup: interact::Lookup =
            Rc::new(move |id: &str| found.upgrade().and_then(|mounted| mounted.state.borrow().tree.widget(id)));
        let found = Rc::downgrade(&mounted);
        let nearest: interact::Nearest =
            Rc::new(move |path: &[u32]| found.upgrade().and_then(|mounted| mounted.state.borrow().tree.nearest(path)));
        let owned = Owner::mount(
            &input.plugin,
            &surface.name,
            owner.clone(),
            mounted.root.clone(),
            (lookup, nearest),
            input.deliver.clone(),
            (mounted.id.clone(), mounted.alive()),
        );
        let found = Rc::downgrade(&mounted);
        // A scroll with an id brings the node into view once the solve laid it out, as its `To` verb does; one without
        // one does so from the last frame's layout.
        owned.set_reveal(Rc::new(move |node: &str, widget: &AnyWidget| {
            let Some(mounted) = found.upgrade() else { return };
            let scrolls = mounted.state.borrow().tree.scrolls_holding(widget);
            for (id, scroll) in scrolls {
                match id {
                    Some(id) => behave::reveal(&mounted, &id, node),
                    None => drop(scroll.scroll_into_view(widget)),
                }
            }
        }));
        let deliver: interact::Deliver =
            input.deliver.clone().unwrap_or_else(|| Rc::new(|_, _, _| abi::interact::Handled::Pass));
        if matches!(surface.at, v2::Place::Dialog(_)) {
            owned.mark_dialog();
        }
        owned.register(host, &input.layers, &deliver);
        // A surface that asks hears its mount begin before its first view, as a render claim's `on_mount`.
        mounted.tell_mount(host, true);
        *mounted.holder.borrow_mut() = Some(owned);
        let weak = Rc::downgrade(&mounted);
        // The host's own state and the terminal's size change outside change batches. A view that ran after the last
        // change of the host's state has seen it: a notice of it, which comes later, calls no view.
        let watch = host.watch(Rc::new(move |changed: &abi::Changed| {
            if let (Some(mounted), Some(host)) = (weak.upgrade(), owner.upgrade()) {
                // A view now would see the room of the last solve: a laid-out mount hears the terminal's size from
                // the solve that gives it, in the same frame.
                if changed.size && !changed.local && mounted.laid.get() {
                    mounted.resized.set(0);
                    return mounted.draw_when_solved();
                }
                let seen = host.local_revision().is_some_and(|now| mounted.revision.get() == Some(now));
                if changed.size || !seen {
                    mounted.draw(host.as_ref(), changed);
                }
            }
        }));
        *mounted.watch.borrow_mut() = watch;
        // The room the surface is given decides its input: a view runs again, in the same frame after the solve, once
        // its root is laid out at another size than the view saw. A slot's root follows its content, so at most two of
        // these run in a row before another cause draws it.
        let (weak, app) = (Rc::downgrade(&mounted), host.app().clone());
        mounted.root.on_resize(move |_, rect| {
            let Some(mounted) = weak.upgrade() else { return };
            // What `layout` named may have moved with it, also when it is first laid out.
            mounted.laid.set(true);
            behave::arm(&app);
            // Only a slot's root follows its content; a surface that fills its room follows every resize of it, as a
            // splitter drag gives.
            let latched = !mounted.fills && mounted.resized.get() >= 2;
            if (rect.width as u16, rect.height as u16) == mounted.seen.get() || latched {
                return;
            }
            mounted.resized.set(mounted.resized.get() + 1);
            mounted.pending.set(false);
            mounted.draw_when_solved();
        });
        // A panel's and an overlay's first view runs as their first layout gives them their room, once the host shows
        // them: it sees how they show (`SurfaceInput::panel`) and their size, so one view draws them.
        match fills {
            true if mounted.pending.get() => {}
            // A route's first view runs once the page it replaces is gone, whose keymap layers go in this turn's
            // deferred work, before the next frame: the view sees the keymap the route has.
            true => {
                let weak = Rc::downgrade(&mounted);
                host.app().defer(move |_| {
                    if let (Some(mounted), Some(host)) = (weak.upgrade(), mounted_owner(&weak)) {
                        mounted.draw(host.as_ref(), &abi::Changed::everything());
                    }
                });
            }
            false => mounted.draw(host, &abi::Changed::everything()),
        }
        mounted
    }

    /// Calls the view and adopts its tree, for a cause other than its size: `changed` is what the view hears changed
    /// ([`v2::SurfaceInput::changed`]).
    pub fn draw(&self, host: &dyn Host, changed: &abi::Changed) {
        if self.pending.get() {
            return;
        }
        self.resized.set(0);
        self.draw_sized(host, changed);
    }

    /// Only a successful view settles focus. Restyling the last tree is not a new view.
    fn settle_pending(&self, host: &dyn Host) {
        if let Some(owner) = self.holder() {
            owner.settle_pending(host);
        }
    }

    /// What the mount holds of the input.
    pub fn holder(&self) -> Option<Rc<Owner>> {
        self.holder.borrow().clone()
    }

    /// Calls the view and adopts its tree; on a refusal, once more for a whole tree. A revision the frame has no rows
    /// left for, by what the last one built, waits for the next frame; a first view does not.
    fn draw_sized(&self, host: &dyn Host, changed: &abi::Changed) {
        let estimate = {
            let state = self.state.borrow();
            state.last.is_some().then(|| state.tree.rows())
        };
        if let Some(estimate) = estimate
            && !limits::frame_room(host.app(), estimate)
        {
            return self.draw_next_frame(host.app(), changed);
        }
        let theme = host.theme();
        for _ in 0..2 {
            let full = {
                let state = self.state.borrow();
                state.last.is_none() || state.refused
            };
            let Some(Called { node, staged, mut memo }) = self.call_view(host, &theme, full, changed) else {
                self.wipe();
                return;
            };
            // A keep of the last tree's root keeps the mount as it is: nothing to adopt and no frame, when the pass
            // would change nothing: no node shows what the host reads again (a tool call's output), and the tree is in
            // the theme of the moment. The memo table stays as it is: the next view discards what this one staged.
            if !full && staged.is_empty() && self.keeps_root(&node) && self.settled(&theme) {
                let mut state = self.state.borrow_mut();
                let size = memo.len() as i64;
                book(&self.plugin, |ledger| ledger.memo_entries += size - state.booked);
                (state.memo, state.booked) = (memo, size);
                drop(state);
                self.settle_pending(host);
                return;
            }
            let result = self.adopt(host, &theme, vec![node], &staged, full);
            let mut state = self.state.borrow_mut();
            match result {
                Ok(()) => {
                    if let Some(last) = &state.last {
                        memo.finish(last);
                    }
                    let size = memo.len() as i64;
                    book(&self.plugin, |ledger| ledger.memo_entries += size - state.booked);
                    (state.memo, state.booked, state.refused) = (memo, size, false);
                    drop(state);
                    let mut handed = self.handed.borrow_mut();
                    if !handed.is_empty() {
                        self.state.borrow().tree.restore_drafts(&mut handed);
                        handed.clear();
                    }
                    drop(handed);
                    self.settle_pending(host);
                    return;
                }
                Err(refused) => {
                    // Discard the refused tree's staged content and memo values before any full retry.
                    memo.clear();
                    book(&self.plugin, |ledger| ledger.memo_entries -= state.booked);
                    (state.memo, state.booked) = (memo, 0);
                    if state.refused {
                        drop(state);
                        self.wipe();
                        (self.fail)(format!("{} refused twice in a row: {refused}", self.id.surface));
                        return;
                    }
                    // Only a keep the host does not hold is mended by a whole tree; any other refusal is the plugin's
                    // error, and fails it at once.
                    if !matches!(refused, Refused::Unknown(_) | Refused::Kept(_)) {
                        drop(state);
                        self.wipe();
                        (self.fail)(format!("{} broke the contract: {refused}", self.id.surface));
                        return;
                    }
                    log::warn!("surface {}: {refused}; asking for a whole tree", self.id.surface);
                    state.refused = true;
                }
            }
        }
    }

    /// Tells the plugin of a surface that asks that this mount began or is ending. The plugin hears it, not the mount:
    /// what it starts is the plugin's and outlives the mount, as an `on_mount`'s does (a read the next mount shows),
    /// and it ends with the plugin's activation, as a command's does.
    fn tell_mount(&self, host: &dyn Host, mounted: bool) {
        let Some(deliver) = self.input.deliver.as_ref().filter(|_| self.input.mounts) else { return };
        deliver(host, &self.input.activation, &self.mount_event(mounted));
    }

    /// [`abi::interact::Event::Mount`] for this mount, with a slot surface's input.
    fn mount_event(&self, mounted: bool) -> abi::interact::Event {
        let slot = (!self.path.is_empty()).then(|| {
            let mut slot = abi::SlotInput::default();
            crate::node::take_input(&mut slot, &self.slot_input.borrow());
            slot
        });
        abi::interact::Event::Mount { mount: self.id.clone(), mounted, slot }
    }

    /// Whether a pass over the tree as it is would change nothing: no node shows a tool call's output, which the host
    /// reads again each revision, and its widgets are painted in `theme`.
    fn settled(&self, theme: &Theme) -> bool {
        let state = self.state.borrow();
        state.tree.is_static() && state.tree.styled_in(theme)
    }

    /// Whether `node` is a keep of the root of the tree (the last accepted tree may itself be that keep).
    fn keeps_root(&self, node: &Node) -> bool {
        let Node::Keep { key } = node else { return false };
        self.state.borrow().tree.nodes.first().and_then(|root| root.node.id()) == Some(key.as_str())
    }

    /// Calls the view as the next paint starts, once however many causes ask for it, with what each said changed.
    fn draw_next_frame(&self, app: &App, changed: &abi::Changed) {
        if let Some(waiting) = self.deferred.borrow_mut().as_mut() {
            return merge(waiting, changed);
        }
        *self.deferred.borrow_mut() = Some(changed.clone());
        crate::reconcile::Tree::defer();
        let weak = self.weak();
        app.animate(move |_, _| {
            if let (Some(mounted), Some(host)) = (weak.upgrade(), mounted_owner(&weak)) {
                let changed = mounted.deferred.borrow_mut().take().unwrap_or_default();
                mounted.draw_sized(host.as_ref(), &changed);
            }
            false
        });
    }

    /// Drops all the mount holds but itself: its plugin failed, so it shows nothing more and the behaviors leave it.
    fn wipe(&self) {
        behave::detach(&self.app, self);
        *self.behave.borrow_mut() = behave::State::default();
        self.images.release_all();
        let mut state = self.state.borrow_mut();
        state.tree.take_drafts(&mut self.handed.borrow_mut());
        state.tree.clear(&self.root);
        state.last = None;
        state.content.dropped.clear();
        let (content, memo) = (std::mem::take(&mut state.content.held), std::mem::take(&mut state.booked));
        state.memo.clear();
        self.release_content(&content);
        book(&self.plugin, |ledger| ledger.memo_entries -= memo);
    }

    /// Gives back what `content` held: the ledger's count and the plugin's charge.
    fn release_content(&self, content: &ContentMap) {
        let bytes: u64 = content.values().map(|bytes| bytes.len() as u64).sum();
        limits::release(&self.plugin, limits::Kind::Content, bytes);
        book(&self.plugin, |ledger| {
            ledger.content -= content.len() as i64;
            ledger.content_bytes -= bytes as i64;
        });
    }

    /// Takes the theme without a call: the last tree is adopted again in it. A surface that reads the palette
    /// gets a view instead.
    pub fn restyle(&self, host: &dyn Host) {
        let last = self.state.borrow().last.as_ref().filter(|_| !self.palette).cloned();
        match last {
            Some(last) => {
                let theme = host.theme();
                if let Err(refused) = self.adopt(host, &theme, last, &ContentMap::default(), false) {
                    log::error!("surface {}: its last tree again: {refused}", self.id.surface);
                }
            }
            _ => self.draw(host, &abi::Changed::everything()),
        }
    }

    /// What the view returned and asked for; `None` when the call failed.
    fn call_view(&self, host: &dyn Host, theme: &Theme, full: bool, changed: &abi::Changed) -> Option<Called> {
        // Only a surface that says it reads the palette gets it.
        let palette = match self.palette {
            true => palette(&mut self.state.borrow_mut().palette, host, theme),
            false => v2::Palette::default(),
        };
        let rect = self.root.rect();
        // Before its first frame a surface has no size of its own; the terminal's stands in, which is a route's: a
        // plugin route shows no tabs and fills the page.
        let (width, height) = match (rect.width as u16, rect.height as u16) {
            (0, _) | (_, 0) => host.app().size(),
            size => size,
        };
        // The host's own state changed since the last view: this view hears it as `local`, as its notice, which
        // comes later, calls no view once this one ran.
        let revision = host.local_revision();
        let local = revision != self.revision.replace(revision);
        self.seen.set((width, height));
        let panel = match self.input.panel {
            true => host.panel_input(&self.input.plugin, &self.id.surface),
            false => None,
        };
        // The input is refilled in place, so a view call allocates nothing for it in the steady state.
        let mut input = std::mem::take(&mut *self.viewed.borrow_mut());
        (input.width, input.height, input.palette, input.full, input.panel) = (width, height, palette, full, panel);
        input.changed.clone_from(changed);
        input.changed.all |= full;
        input.changed.local |= local;
        if !self.path.is_empty() {
            let slot = input.slot.get_or_insert_with(abi::SlotInput::default);
            crate::node::take_input(slot, &self.slot_input.borrow());
            (slot.width, slot.height) = (width, height);
        }
        let owner = self.holder().unwrap_or_else(|| Owner::activation(&self.input.plugin, self.owner.clone()));
        // The view works on the mount's table; what it stages there the host keeps only with its tree.
        let mut memo = std::mem::take(&mut self.state.borrow_mut().memo);
        let given = RefCell::new(HashMap::new());
        // A release is the plugin's word that it names the handle no more, so it holds also when the tree is
        // refused: the plugin forgot the handle either way.
        let mut release = |handle| {
            self.images.release(ImageKey::Content(handle));
            if given.borrow_mut().remove(&handle).is_some() {
                return;
            }
            let mut state = self.state.borrow_mut();
            if let Some(bytes) = state.content.remove(&handle) {
                drop(state);
                self.release_content(&HashMap::from([(handle, bytes)]));
            }
        };
        // Preserve the post-solve layout read before entering the plugin; its input is the size above.
        if self.laid.get() && self.root.is_visible() {
            let _ = self.root.rect();
        }
        let mut node = None;
        let called = (self.renderer.call)("view", host, &owner, &mut |read| {
            let mut content = |bytes| give_content(&given, bytes);
            let mut view = v2::View::new(read, &input, &self.id, &mut memo, &mut content, &mut release);
            node = Some((self.renderer.view)(&mut view));
        });
        let viewed = node.filter(|_| called);
        *self.viewed.borrow_mut() = input;
        let Some(node) = viewed else {
            self.state.borrow_mut().memo = memo;
            return None;
        };
        let staged = given.take();
        Some(Called { node, staged, memo })
    }

    /// Adopts `nodes`, with the content `staged` gives, or refuses them and changes nothing.
    fn adopt(
        &self,
        host: &dyn Host,
        theme: &Theme,
        mut nodes: Vec<Node>,
        staged: &ContentMap,
        full: bool,
    ) -> Result<(), Refused> {
        ADOPTED.set(ADOPTED.get() + 1);
        // A slot's root takes its node's layout, and the node fills the root (`node::Mount` does the same). The tree
        // is kept as it came, so a later adoption of it takes the same.
        let mut taken = None;
        if !self.fills
            && let Some(
                Node::Box { layout, .. }
                | Node::Text { layout, .. }
                | Node::Scroll { layout, .. }
                | Node::Canvas { layout, .. },
            ) = nodes.first_mut()
            && crate::reconcile::sizes_ok(layout)
        {
            taken = Some(crate::node::take_layout(layout));
        }
        // A focus in the mount that the new tree takes away (a node gone, or built again) comes back after it.
        let focused =
            self.holder().map(|owner| owner.focused()).filter(|focused| focused.surface || focused.node.is_some());
        let mut state = self.state.borrow_mut();
        let State { tree, content, last, .. } = &mut *state;
        let sources = content.stage(&self.plugin, staged);
        let restyled = !tree.styled_in(theme);
        let mut result = Ok(());
        (self.host_time)(&mut || {
            result =
                self.reconciling(host, theme, tree, &sources, full, |env, tree| tree.apply(env, &self.root, &nodes));
        });
        let attempt = self.images.take_attempt();
        if let Err(refused) = result {
            drop(state);
            // A refused view's content is not the mount's: neither are the pictures it started, its content's too.
            attempt.into_iter().for_each(|key| self.images.release(key));
            return Err(refused);
        }
        if let Some(owner) = self.holder() {
            owner.set_tree(tree.ids().map(str::to_owned).collect(), tree.focusable());
        }
        // An image given inline that the tree no longer shows goes: nothing can name it again but its bytes.
        self.images.keep_shown(tree);
        self.reindex();
        behave::arm(host.app());
        if !self.fills {
            if let Some(taken) = taken {
                if self.layout.get() != Some(taken) {
                    crate::node::root_layout(&self.root, &taken);
                    self.layout.set(Some(taken));
                }
                if let Some(
                    Node::Box { layout, .. }
                    | Node::Text { layout, .. }
                    | Node::Scroll { layout, .. }
                    | Node::Canvas { layout, .. },
                ) = nodes.first_mut()
                {
                    *layout = taken;
                }
            }
            // A hidden root box shows nothing in the slot, not even the gap the slot's parent puts before it.
            self.root.visible(!tree.is_empty() && !tree.nodes.first().is_some_and(|root| root.node.is_hidden()));
        }
        *last = Some(tree.admitted(nodes));
        sources.commit(|bytes| {
            book(&self.plugin, |ledger| {
                ledger.content += 1;
                ledger.content_bytes += bytes;
            });
        });
        drop(state);
        self.repaint(restyled);
        if let (Some(owner), Some(focused)) = (self.holder(), focused) {
            owner.restore_focus(host, focused.node.as_deref());
        }
        host.app().request_redraw();
        Ok(())
    }

    /// One call of the surface's draw for canvas `id` at `frame` ([`canvas::Draw`]).
    fn draw_canvas(&self, id: &str, frame: v2::Frame) -> Option<Option<canvas::Drawn>> {
        let host = self.owner.upgrade()?;
        let owner = self.holder()?;
        let draw = self.renderer.draw.as_ref()?;
        let (mut ran, mut list) = (false, None);
        // A call that panicked set no list; one that was refused did not run.
        (self.renderer.call)("draw", &*host, &owner, &mut |read| {
            ran = true;
            list = draw(&mut v2::Draw { read, mount: &self.id, canvas: id, frame });
        });
        ran.then(|| list.map(|list| Ok(list.into_bytes())))
    }

    /// Reconcile a new tree or an existing list window against the same source rules.
    fn reconciling<R>(
        &self,
        host: &dyn Host,
        theme: &Theme,
        tree: &mut Tree,
        sources: &Admission<'_>,
        full: bool,
        f: impl FnOnce(&Env<'_>, &mut Tree) -> R,
    ) -> R {
        let owner = self.owner.clone();
        let act: Act = Rc::new(move |action| crate::node::act(&owner, action));
        let slot = |path: &str| {
            let within = self.within.as_ref().filter(|_| slot::PATHS.contains(&path));
            match within.map(|within| within.mount(path, self.slot_input.borrow().clone())) {
                Some(Ok(mounted)) => Some(crate::SlotMount(mounted)),
                _ => {
                    log::warn!("surface {} cannot show slot {path}: it is not a slot inside its own", self.id.surface);
                    None
                }
            }
        };
        // An image is admitted and decoded once a source: nodes that show the same content share it.
        let image = |source: &Source| {
            let mount = self.weak() as Weak<dyn Shows>;
            self.images.of(host.app(), source, |handle| sources.bytes(handle).cloned(), mount)
        };
        let owner = self.holder().map(|owner| Rc::downgrade(&owner));
        let env = Env {
            host,
            theme,
            act: &act,
            slot: &slot,
            source: &|input| sources.text(host, input),
            measure: &|input| sources.measure(host, input),
            content: &|handle| sources.bytes(&handle).is_some() || sources.dropped(handle),
            dropped: &|handle| sources.dropped(handle),
            image: &image,
            full,
            draw: self.drawer.get(),
            owner: owner.as_ref(),
            plugin: Some(&self.plugin),
            item: false,
            fence: None,
        };
        f(&env, tree)
    }

    /// After a solve: the windows of the tree's lists. Whether one changed.
    pub(crate) fn windows(&self) -> bool {
        let Some(host) = self.owner.upgrade() else { return false };
        let theme = host.theme();
        let mut state = self.state.borrow_mut();
        let State { tree, content, .. } = &mut *state;
        if !tree.has_lists() {
            return false;
        }
        let mut changed = false;
        (self.host_time)(&mut || {
            let empty = ContentMap::default();
            let sources = content.stage(&self.plugin, &empty);
            changed =
                self.reconciling(host.as_ref(), &theme, tree, &sources, false, |env, tree| tree.resolve_lists(env));
        });
        if changed {
            host.app().request_redraw();
        }
        changed
    }

    /// Calls the view for the room of the next solve, after it in its frame: the behaviors' hook, walked after the
    /// root, calls [`Surface::draw_solved`].
    fn draw_when_solved(&self) {
        self.sized.set(true);
        behave::arm(&self.app);
    }

    /// Calls the view a resize asked for, if one did: what the solve gave the root is its input.
    pub(crate) fn draw_solved(&self) {
        if self.sized.replace(false)
            && let Some(host) = self.owner.upgrade()
        {
            self.draw_sized(host.as_ref(), &abi::Changed { size: true, ..abi::Changed::default() });
        }
    }

    /// Whether a resize asked for a view the behaviors have not called yet.
    pub(crate) fn sized(&self) -> bool {
        self.sized.get()
    }

    /// Calls the view again, as `layout` asked.
    pub(crate) fn draw_again(&self) {
        if let Some(host) = self.owner.upgrade() {
            self.draw(host.as_ref(), &abi::Changed { woken: true, ..abi::Changed::default() });
        }
    }

    /// What stands for the mount while it lives: what its route's commands and its scroll handler ask for ends with it.
    pub(crate) fn alive(&self) -> Weak<()> {
        Rc::downgrade(&self.alive)
    }

    /// Whether a solve has laid its root out.
    pub(crate) fn laid(&self) -> bool {
        self.laid.get()
    }

    /// The mount, weakly.
    pub(crate) fn weak(&self) -> Weak<Surface> {
        self.this.borrow().clone()
    }

    pub(crate) fn app(&self) -> &App {
        &self.app
    }

    /// The mount's node that has the focus now.
    fn focused_node(&self) -> Option<String> {
        self.holder.borrow().as_ref().and_then(|owner| owner.focused().node)
    }

    /// Notes the node that has the focus as a remount begins ([`crate::behave::remount`]), or forgets it.
    pub(crate) fn note_focus(&self, begins: bool) {
        *self.remounted.borrow_mut() = self.focused_node().filter(|_| begins);
    }

    /// The page theme.
    pub(crate) fn theme(&self) -> Option<Theme> {
        self.owner.upgrade().map(|host| host.theme())
    }
}

/// The palette of `theme`, which `cache` keeps while the theme stays.
pub(crate) fn palette(cache: &mut Option<(Theme, v2::Palette)>, host: &dyn Host, theme: &Theme) -> v2::Palette {
    if let Some((cached, palette)) = cache
        && cached == theme
    {
        return palette.clone();
    }
    let colors = theme
        .list()
        .into_iter()
        .map(|(token, color)| (token, abi::Rgba::new(color.r, color.g, color.b, color.a)))
        .collect();
    let palette = v2::Palette { mode: abi_mode(host.theme_mode()).into(), colors };
    *cache = Some((theme.clone(), palette.clone()));
    palette
}

impl Drop for Surface {
    fn drop(&mut self) {
        // The plugin hears the mount end; a failed or disabled one's calls are refused and hear nothing.
        if let Some(host) = self.owner.upgrade() {
            // Sample focus before notifying the host, as on remount.
            let _focused = self.remounted.take().or_else(|| self.focused_node());
            self.tell_mount(&*host, false);
        }
        behave::detach(&self.app, self);
        if let Some(owner) = self.holder.get_mut().take() {
            owner.end();
        }
        // What the mount asked for and still waits ends once it is gone: the pipe's fetch settles now.
        let key = crate::loader::requests::mount_key(&Rc::downgrade(&self.alive));
        crate::defer(&self.owner, move |_| {
            crate::loader::requests::cancel_closed(key);
        });
        self.images.release_all();
        let state = self.state.get_mut();
        let (content, memo) = (std::mem::take(&mut state.content.held), state.booked);
        self.release_content(&content);
        book(&self.plugin, |ledger| {
            ledger.mounts -= 1;
            ledger.memo_entries -= memo;
        });
    }
}

impl Shows for Surface {
    fn pictures(&self) -> &Pictures {
        &self.images
    }

    fn host_time(&self) -> &HostTime {
        &self.host_time
    }

    fn show(&self, key: ImageKey, image: Option<&opentui::native::Image>) {
        self.state.borrow().tree.each_image(&mut |source, node| {
            if ImageKey::of(source) == Some(key) {
                node.set(image.cloned());
            }
        });
    }
}

impl Claimed for Rc<Surface> {
    fn root(&self) -> View {
        self.root.clone()
    }

    /// It views again with the slot's new input, and keeps its mount.
    fn set_input(&self, input: &SlotInput) -> bool {
        let Some(host) = self.owner.upgrade() else { return false };
        *self.slot_input.borrow_mut() = input.clone();
        self.sync(&*host, &abi::Changed::everything());
        true
    }

    fn sync(&self, host: &dyn Host, changed: &abi::Changed) {
        self.draw(host, changed);
        self.state.borrow().tree.each_slot(&mut |slots| slots.sync(host, Some(changed)));
    }

    fn restyle(&self, host: &dyn Host) -> bool {
        Surface::restyle(self, host);
        // The slots it shows keep their claims; they take the theme as their own.
        let mut done = true;
        self.state.borrow().tree.each_slot(&mut |slots| done &= slots.restyle(host));
        done
    }

    fn closing(&self) -> Option<crate::Effect> {
        // The plugin hears it, not the mount, which ends with the dialog: what it asks for is the activation's.
        let (deliver, activation) = (self.input.deliver.clone()?, self.input.activation.clone());
        let event = abi::interact::Event::Closed { surface: self.id.surface.clone() };
        Some(Box::new(move |host| {
            deliver(host, &activation, &event);
        }))
    }

    fn drafts(&self) -> crate::reconcile::Drafts {
        let mut drafts = std::mem::take(&mut *self.handed.borrow_mut());
        self.state.borrow().tree.take_drafts(&mut drafts);
        drafts
    }

    fn hand(&self, drafts: crate::reconcile::Drafts) {
        *self.handed.borrow_mut() = drafts;
    }

    fn clear_field(&self, host: &dyn Host) -> bool {
        let Some((node, seq)) = self.state.borrow().tree.clear_focused_field(host.app()) else { return false };
        if let Some(owner) = self.holder() {
            owner.hear(&abi::interact::Event::Change { node, text: String::new(), seq });
        }
        true
    }
}

impl crate::activation::Drawn for Surface {
    fn woken(&self, host: &dyn Host) {
        // A mount whose first view is still to come (a route's runs after the turn) sees the plugin's state then.
        if self.state.borrow().last.is_none() {
            return;
        }
        self.draw(host, &abi::Changed { woken: true, ..abi::Changed::default() });
    }
}

/// The host of the mount `weak` names.
fn mounted_owner(weak: &Weak<Surface>) -> Option<Rc<dyn Host>> {
    weak.upgrade()?.owner.upgrade()
}

/// The text tool call `part` returned, as the transcript shows it: its content items, a file by its name; nothing
/// while it streams its input or runs, and `None` while the host has not loaded it.
pub(crate) fn part_output(host: &dyn Host, part: &v2::PartRef) -> Option<String> {
    use opencode_plugin_abi::types::{SessionMessageAssistantContentItem, SessionMessageInfo, ToolContent};
    let mut found = None;
    host.read(&mut |read| {
        read.messages(&part.session, &mut |messages| {
            let tool = messages.iter().rev().find_map(|message| match message {
                SessionMessageInfo::Assistant(assistant) => assistant.content.iter().find_map(|item| match item {
                    SessionMessageAssistantContentItem::Tool(tool) if tool.id == part.part => Some(tool),
                    _ => None,
                }),
                _ => None,
            });
            found = tool.map(|tool| {
                opencode_ui::tool_info::tool_display_content(&tool.state)
                    .iter()
                    .filter_map(|content| match content {
                        ToolContent::Text(text) => Some(text.text.as_str()),
                        ToolContent::File(file) => {
                            Some(file.name.as_ref().and_then(Option::as_deref).unwrap_or(file.uri.as_str()))
                        }
                        ToolContent::Unknown(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        });
    });
    found
}

/// Checks the image header and per-image limits before decoding.
pub fn within_bounds(bytes: &[u8]) -> bool {
    let limits = limits::get();
    crate::image::size(bytes).is_some_and(|(width, height)| {
        bytes.len() as u64 <= limits.image_bytes && u64::from(width.max(height)) <= limits.image_side
    })
}

/// Decodes within the image budget. Invalid or oversized input has no size.
pub fn decoded_size(app: &App, bytes: &[u8]) -> Option<(u32, u32)> {
    match decode(app, bytes) {
        Picture::Ready(image) => image.info().ok().map(|info| (info.width, info.height)),
        Picture::Decoding(..) | Picture::Pending | Picture::Over => None,
    }
}

/// Oversized images get a placeholder; undecodable images show nothing.
fn decode(app: &App, bytes: &[u8]) -> Picture {
    let Some((width, height)) = crate::image::size(bytes) else {
        log::warn!("an image node's bytes are not a PNG, GIF, JPEG or WebP image");
        return Picture::Pending;
    };
    let limits = limits::get();
    if bytes.len() as u64 > limits.image_bytes || u64::from(width.max(height)) > limits.image_side {
        log::warn!("an image node of {width}x{height} pixels in {} bytes is past what the host decodes", bytes.len());
        return Picture::Over;
    }
    crate::reconcile::count_decoded();
    let image = opentui::native::Image::decode(app.session().context(), bytes)
        .map_err(|error| log::warn!("an image node does not decode: {error}"))
        .ok();
    // An image whose header names another size than it decodes to is not shown.
    let named = |info: opentui::native::ImageInfo| {
        (info.width, info.height) == (width, height) || (info.height, info.width) == (width, height)
    };
    match image {
        Some(image) if image.info().is_ok_and(named) => Picture::Ready(image),
        _ => Picture::Pending,
    }
}

/// Both surfaces and claimed parts own their handles and their measurement cache until release.
#[derive(Default)]
pub(crate) struct MountContent {
    pub(crate) held: ContentMap,
    dropped: HashSet<ContentRef>,
    measures: Measures,
}

/// A refusal drops the plan, not the mount's accepted content.
pub(crate) struct Admission<'a> {
    plugin: &'a str,
    owner: &'a mut MountContent,
    given: &'a ContentMap,
    over: HashSet<ContentRef>,
    admitted: u64,
}

impl MountContent {
    pub(crate) fn remove(&mut self, handle: &ContentRef) -> Option<Arc<[u8]>> {
        self.dropped.remove(handle);
        self.held.remove(handle)
    }

    pub(crate) fn stage<'a>(&'a mut self, plugin: &'a str, given: &'a ContentMap) -> Admission<'a> {
        // Plan in handle order, not hash order. A later, smaller item may still fit.
        let mut room = if given.is_empty() { 0 } else { limits::room(plugin, limits::Kind::Content, 0) };
        let mut ordered: Vec<_> = given.iter().collect();
        ordered.sort_by_key(|(handle, _)| handle.0);
        let (mut admitted, mut over) = (0, HashSet::new());
        for (handle, bytes) in ordered {
            let size = bytes.len() as u64;
            match room.checked_sub(size) {
                Some(left) => (room, admitted) = (left, admitted + size),
                None => drop(over.insert(*handle)),
            }
        }
        Admission { plugin, owner: self, given, over, admitted }
    }
}

impl Admission<'_> {
    pub(crate) fn bytes(&self, handle: &ContentRef) -> Option<&Arc<[u8]>> {
        self.owner.held.get(handle).or_else(|| self.given.get(handle))
    }

    pub(crate) fn dropped(&self, handle: ContentRef) -> bool {
        self.owner.dropped.contains(&handle) || self.over.contains(&handle)
    }

    pub(crate) fn text(&self, host: &dyn Host, source: &Source) -> Option<Rc<str>> {
        match source {
            Source::Text(text) => Some(Rc::from(text.as_str())),
            Source::Content(id) => self.bytes(id).map(|bytes| Rc::from(String::from_utf8_lossy(bytes).as_ref())),
            Source::PartOutput(part) => part_output(host, part).map(|text| Rc::from(text.as_str())),
        }
    }

    pub(crate) fn measure(&self, host: &dyn Host, source: &Source) -> Measure {
        match source {
            Source::Content(id) => self.bytes(id).map(|bytes| self.owner.measures.of(*id, bytes)).unwrap_or_default(),
            Source::Text(text) => measure(text),
            Source::PartOutput(part) => part_output(host, part).as_deref().map(measure).unwrap_or_default(),
        }
    }

    /// Only an accepted tree commits its handles. Each owner keeps its own ledger.
    pub(crate) fn commit(self, mut book: impl FnMut(i64)) {
        for (handle, bytes) in self.given {
            if self.over.contains(handle) {
                self.owner.dropped.insert(*handle);
                continue;
            }
            book(bytes.len() as i64);
            self.owner.held.insert(*handle, bytes.clone());
        }
        limits::recharge(self.plugin, limits::Kind::Content, 0, self.admitted);
        self.owner.measures.retain(|handle| self.owner.held.contains_key(handle));
    }
}

#[cfg(test)]
mod picture_cleanup_tests {
    use super::*;

    #[test]
    fn inline_picture_cleanup_keeps_shown_and_never_discards_content() {
        let host = crate::tests::host();
        let theme = host.theme();
        let act: Act = Rc::new(|_| ());
        let env = Env {
            host: host.as_ref(),
            theme: &theme,
            act: &act,
            slot: &|_| None,
            source: &|_| None,
            measure: &|_| Measure::default(),
            content: &|handle| handle == ContentRef(7),
            dropped: &|_| false,
            image: &|_| Picture::Pending,
            full: false,
            draw: None,
            owner: None,
            plugin: None,
            item: false,
            fence: None,
        };
        let root = View::new(host.app()).width(Length::Percent(100.0));
        host.app.root().add(&root);
        let mut tree = Tree::default();
        let inline = Source::Text("inline picture".into());
        let kept = ImageKey::of(&inline).unwrap();
        let gone = ImageKey::of(&Source::Text("another picture".into())).unwrap();
        let content = ImageKey::Content(ContentRef(7));
        let image = |content| Node::Image { id: None, content, fit: v2::Fit::Contain, layout: abi::Layout::default() };
        tree.apply(&env, &root, &[Node::column(vec![image(inline), image(Source::Content(ContentRef(7)))])]).unwrap();

        let pictures = Pictures::new(Rc::from("inline-cleanup-test"));
        pictures.keep_shown(&tree);
        assert!(pictures.held.borrow().is_empty());
        pictures.put(content, (Picture::Pending, Charge::Job(1)));
        pictures.keep_shown(&tree);
        assert_eq!(pictures.held.borrow().len(), 1);
        pictures.put(kept, (Picture::Pending, Charge::Job(2)));
        pictures.put(gone, (Picture::Pending, Charge::Job(3)));
        pictures.keep_shown(&tree);
        assert!(pictures.held.borrow().contains_key(&kept));
        assert!(pictures.held.borrow().contains_key(&content));
        assert!(!pictures.held.borrow().contains_key(&gone));
        tree.clear(&root);
        pictures.keep_shown(&tree);
        assert_eq!(pictures.held.borrow().len(), 1);
        assert!(pictures.held.borrow().contains_key(&content));
        pictures.release_all();
    }
}
