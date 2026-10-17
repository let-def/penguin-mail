//! The middle pane: threads of the current mailbox, or search results.
//! One page of rows loads at a time; scrolling near the end asks for more.
//! Every row is held once, behind an `Rc`, and shared with the list model.
//!
//! Rows of one topic that sit near each other are drawn together as
//! a bundle ([`bundles`]), so the model holds a bundle's header, trailer
//! or summary between the rows. A position in the model is therefore an
//! item, and only some items are rows: everything that maps a position to
//! a row goes through the layout.

mod bundle_line;
mod bundles;
mod entry;
mod filters;
mod pointed;
mod pull;
mod sort;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use crate::ui::safe_popover::safe_popup_at;
use adw::prelude::*;
use gtk::{gdk, gio, glib, graphene};
use mailrs_client::listing::places::Folders;
use mailrs_client::press::aftermath::covers;
use mailrs_domain::{AccountId, Target, ThreadSummary};

use super::sidebar::DRAG_MAIL;
use super::thread_row::{Avatar, OpenMenu, RowButton, RowButtons, ThreadRow};
use crate::logos::Logos;
use crate::photos::ContactPhotos;
use bundle_line::{BundleLine, Handlers, Kind};
use bundles::{Entry, Layout, Opened};
use mailrs_client::diff::edits;
use mailrs_client::listing::navigation::{Navigation, neighbour};
use mailrs_client::seasonal::look::is_inbox_zero;
use mailrs_client::seasonal::play::inbox_emptied;
use mailrs_client::settings::TopicSpan;
use mailrs_domain::translate::gettext;

/// The keys that open the menu of the row with the focus, in GTK's
/// accelerator syntax. The Keyboard Shortcuts dialog lists these.
pub use mailrs_client::shortcuts::MENU_KEYS;

/// What is selected in the list.
/// The rows are the ones the list holds, shared rather than copied: a
/// select-all over a large mailbox hands out every row.
pub enum Picked {
    None,
    One(Row),
    Many(Vec<Row>),
}

type Key = (AccountId, String, Option<String>);

/// A row shared between the list model and the rows this pane keeps.
pub type Row = Rc<ThreadSummary>;

/// An automatic read mark and the row revisions it started from.
pub struct Reading {
    pub target: Target,
    original: Vec<Row>,
}

/// Puts the dragged rows on a topic, or with `None` takes them off theirs;
/// true when it took them.
type PutInTopic = dyn Fn(Option<String>) -> bool;

/// How many pages a jump to a topic's next place loads before it gives
/// up on finding one.
const JUMP_PAGES: u8 = 10;

/// One item of the list model: a row, with its place in a bundle when it
/// sits in one, or a line a bundle adds.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    Row(Row, Option<Band>),
    Line(Kind, bundle_line::Shown, Band),
}

/// Where an item sits in its bundle, for the band of colour that marks a
/// bundle from its header to its last line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Band {
    /// Which of the topic colours, `topic-N` in the stylesheet.
    color: usize,
    /// The bundle's header, where the band starts.
    start: bool,
    /// The bundle's last line, where the band ends.
    end: bool,
}

/// The CSS classes a band puts on the row GTK wraps an item in.
const BAND_CLASSES: [&str; 3] = ["bundled", "bundle-start", "bundle-end"];

/// Marks the row GTK wraps `slot` in with `band` once the bind is over.
/// The row is GTK's own and still being put together while a bind runs:
/// so much as holding it then leaves GTK with widgets it no longer knows.
/// By the time the mark goes on, the row may show another item, which
/// then keeps the mark its own bind gives it.
fn band_later(
    item: &gtk::ListItem,
    slot: &gtk::Widget,
    object: &glib::BoxedAnyObject,
    band: Option<Band>,
) {
    let (item, slot, object) = (item.downgrade(), slot.downgrade(), object.downgrade());
    glib::idle_add_local_once(move || {
        let (Some(item), Some(slot), Some(object)) =
            (item.upgrade(), slot.upgrade(), object.upgrade())
        else {
            return;
        };
        let current = item.item().and_downcast::<glib::BoxedAnyObject>();
        if current.as_ref() != Some(&object) {
            return;
        }
        if let Some(wrapper) = slot.parent() {
            mark_band(&wrapper, band);
        }
    });
}

/// Puts `band`'s classes on `wrapper`, the row GTK wraps an item in, and
/// takes off what an earlier item bound to it left there.
fn mark_band(wrapper: &gtk::Widget, band: Option<Band>) {
    for class in BAND_CLASSES {
        wrapper.remove_css_class(class);
    }
    for color in 0..bundles::COLORS {
        wrapper.remove_css_class(&format!("topic-{color}"));
    }
    let Some(band) = band else { return };
    wrapper.add_css_class("bundled");
    wrapper.add_css_class(&format!("topic-{}", band.color));
    if band.start {
        wrapper.add_css_class("bundle-start");
    }
    if band.end {
        wrapper.add_css_class("bundle-end");
    }
}

/// Where the list's focus goes once a change it is told of has landed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Landing {
    /// On the row with this key.
    Row(Key),
    /// On the header of the bundle of this topic that holds this row.
    Bundle(String, Key),
}

/// What the list shows: the rows in list order, laid out in bundles, and
/// the items the model holds for that layout.
#[derive(Default)]
struct Shown {
    rows: Vec<Row>,
    layout: Layout,
    items: Vec<Item>,
    opened: Opened,
    /// Rows a closed bundle keeps showing once read: those the reader
    /// selected in this mailbox, so a row does not vanish as it is read.
    kept: HashSet<Key>,
    /// How rows gather into bundles, if they do; a search lists hits.
    bundling: Option<TopicSpan>,
    /// The mailbox has rows past the last one loaded.
    more: bool,
    /// Where the focus goes after the next change, set before a change
    /// whose effect on the rows only the list can tell.
    landing: Option<Landing>,
    /// A jump down to a topic's next place waiting for more rows: the
    /// topic, the first row of the bundle it left, and the pages it may
    /// still load.
    jump: Option<(String, Key, u8)>,
}

impl Shown {
    fn row_at(&self, position: usize) -> Option<&Row> {
        self.layout.row_at(position).and_then(|r| self.rows.get(r))
    }

    /// The bundle whose header, trailer or summary is at `position`.
    fn bundle_at(&self, position: usize) -> Option<&bundles::Bundle> {
        match self.layout.entries.get(position)? {
            Entry::Header(b) | Entry::Trailer(b) | Entry::Summary(b) => self.layout.bundles.get(*b),
            Entry::Row { .. } => None,
        }
    }

    /// The index of the bundle the item at `position` belongs to: its
    /// header, a line or a row of it.
    fn bundle_index(&self, position: usize) -> Option<usize> {
        match self.layout.entries.get(position)? {
            Entry::Row { bundle, .. } => *bundle,
            Entry::Header(b) | Entry::Trailer(b) | Entry::Summary(b) => Some(*b),
        }
    }

    /// The bundle the item at `position` belongs to.
    fn bundle_of(&self, position: usize) -> Option<&bundles::Bundle> {
        self.bundle_index(position)
            .and_then(|b| self.layout.bundles.get(b))
    }

    /// The bundle of `topic` whose rows include `row`.
    fn bundle_holding(&self, topic: &str, row: &Key) -> Option<&bundles::Bundle> {
        self.layout.bundles.iter().find(|b| {
            mailrs_domain::topic::same(&b.topic, topic)
                && b.members.iter().any(|m| key(&self.rows[*m]) == *row)
        })
    }
}

/// The arrow's choices of how bundles gather, as radio buttons on the
/// window's `topic-span` action. A menu model would draw the same radio
/// items, but GTK points their accessible label at an empty box, so a
/// screen reader would read three nameless items.
fn topic_spans() -> gtk::Popover {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    let popover = gtk::Popover::builder()
        .child(&content)
        .css_classes(["topic-spans"])
        .build();
    let mut first: Option<gtk::CheckButton> = None;
    for span in TopicSpan::ALL {
        let choice = gtk::CheckButton::builder()
            .label(span.label())
            .action_name("win.topic-span")
            .action_target(&span.id().to_variant())
            .build();
        // Grouped, so each draws as a radio button.
        choice.set_group(first.as_ref());
        first.get_or_insert_with(|| choice.clone());
        let pop = popover.clone();
        choice.connect_toggled(move |choice| {
            if choice.is_active() && pop.is_visible() {
                pop.popdown();
            }
        });
        content.append(&choice);
    }
    popover
}

/// How far bundles reach over `rows` for `span`: a week and a month go
/// by each row's newest message on this computer's calendar, with weeks
/// starting where the calendar's do.
fn reach(rows: &[Row], span: TopicSpan) -> bundles::Reach {
    let period = match span {
        TopicSpan::Nearby => return bundles::NEARBY,
        TopicSpan::Week => bundles::Period::Week(mailrs_client::locale_time::week_start_weekday()),
        TopicSpan::Month => bundles::Period::Month,
    };
    bundles::Reach::Periods(
        rows.iter()
            .map(|row| {
                let day = mailrs_client::format::local(row.last_message_at)
                    .map(|when| when.date_naive())
                    .unwrap_or_default();
                bundles::period(day, period)
            })
            .collect(),
    )
}

/// The items for `layout` over `rows`. `threaded` says whether the rows
/// stand for conversations, and `more` whether rows past the last may
/// hold a topic's next place.
fn items_of(rows: &[Row], layout: &Layout, threaded: bool, more: bool) -> Vec<Item> {
    let shown = |b: usize| {
        let bundle = &layout.bundles[b];
        bundle_line::Shown {
            topic: bundle.topic.clone(),
            color: bundles::color_of(&bundle.topic),
            count: bundle.members.len(),
            hidden: bundle.hidden,
            open: bundle.open,
            earlier: bundle.earlier.is_some(),
            later: bundle.later.is_some() || more,
            threaded,
        }
    };
    let bundle_of = |entry: &Entry| match entry {
        Entry::Row { bundle, .. } => *bundle,
        Entry::Header(b) | Entry::Trailer(b) | Entry::Summary(b) => Some(*b),
    };
    let band = |at: usize| {
        let bundle = bundle_of(&layout.entries[at])?;
        let next = layout.entries.get(at + 1).and_then(bundle_of);
        Some(Band {
            color: bundles::color_of(&layout.bundles[bundle].topic),
            start: matches!(layout.entries[at], Entry::Header(_)),
            end: next != Some(bundle),
        })
    };
    layout
        .entries
        .iter()
        .enumerate()
        .map(|(at, entry)| match entry {
            Entry::Row { row, .. } => Item::Row(Rc::clone(&rows[*row]), band(at)),
            // The header draws neither whether the bundle is open nor how
            // many rows it hides, so those stay out of its item: opening
            // or closing then leaves the header's item as it was, and GTK
            // keeps the view anchored to it instead of jumping.
            Entry::Header(b) => Item::Line(
                Kind::Header,
                bundle_line::Shown {
                    open: false,
                    hidden: 0,
                    ..shown(*b)
                },
                band(at).expect("a header sits in its bundle"),
            ),
            Entry::Trailer(b) => Item::Line(
                Kind::Trailer,
                shown(*b),
                band(at).expect("a trailer sits in its bundle"),
            ),
            Entry::Summary(b) => {
                let hidden = layout.bundles[*b]
                    .members
                    .iter()
                    .map(|m| Rc::clone(&rows[*m]))
                    .collect();
                Item::Line(
                    Kind::Summary(hidden),
                    shown(*b),
                    band(at).expect("a summary sits in its bundle"),
                )
            }
        })
        .collect()
}

fn key(row: &ThreadSummary) -> Key {
    (row.account_id, row.id.clone(), row.message_id.clone())
}

/// The row read while it was selected, in a list that shows unread mail
/// only. It stays until the selection moves, so Delete and Archive still
/// advance from it.
#[derive(Default)]
struct Kept {
    key: Option<Key>,
    /// The list no longer holds it, and the row on screen is the old copy.
    restored: bool,
}

impl Kept {
    /// A row taken out on purpose, by a delete or a move, is not kept.
    fn forget_unless_in(&mut self, rows: &[Row]) {
        if !rows.iter().any(|r| self.key.as_ref() == Some(&key(r))) {
            *self = Kept::default();
        }
    }
}

/// `new` with the kept row back in place when a refresh left it out, and
/// whether it was put back. Only a row that is still selected stays.
fn with_kept(
    mut new: Vec<Row>,
    old: &[Row],
    kept: Option<&Key>,
    selected: &HashSet<Key>,
    sort: mailrs_domain::ListSort,
) -> (Vec<Row>, bool) {
    let Some(kept) = kept.filter(|k| selected.contains(*k)) else {
        return (new, false);
    };
    if new.iter().any(|row| key(row) == *kept) {
        return (new, false);
    }
    let Some(row) = old.iter().find(|row| key(row) == *kept) else {
        return (new, false);
    };
    let mut row = Rc::clone(row);
    Rc::make_mut(&mut row).unread = false;
    let at = new.partition_point(|held| sort.cmp(held, &row).is_lt());
    new.insert(at, row);
    (new, true)
}

fn reads_row(target: &Target, row: &ThreadSummary) -> bool {
    row.unread && covers(target, row)
}

/// How the rows draw: preview lines, density, bold unread, bold senders,
/// faces and security marks.
type Appearance = (
    mailrs_client::settings::PreviewLines,
    mailrs_client::settings::ListDensity,
    bool,
    bool,
    bool,
    bool,
);

pub struct ThreadList {
    pub page: adw::NavigationPage,
    pub sidebar_button: gtk::ToggleButton,
    pub search_button: gtk::ToggleButton,
    pub filters: filters::Filters,
    pub sorting: Rc<sort::Sorting>,
    /// Turns bundles on and off through the window's `group-topics`
    /// action, which also grays it out over search hits; its arrow picks
    /// how they gather through `topic-span`.
    group_button: adw::SplitButton,
    /// Where `CategoryBar::install_categories` puts the chips, right under
    /// the header and above the notice cards, so a card never lands
    /// between the header and the chips.
    pub categories_slot: gtk::Box,
    /// The notices' bell in the header and the urgent cards over the
    /// list; the window fills both from its notices.
    pub bell: super::notices::Bell,
    pub search_entry: gtk::SearchEntry,
    search_bar: gtk::SearchBar,
    /// "All Inboxes", and under it the unread count and category.
    title: gtk::Label,
    subtitle: gtk::Label,
    /// The header and the bar at the page's foot, between which New moves
    /// as the window narrows ([`super::narrow_header`]).
    header: adw::HeaderBar,
    compose_button: gtk::Button,
    bottom: gtk::CenterBox,
    /// Sort and Filter's place in the bottom bar, on a phone.
    tools: gtk::Box,
    toolbar: adw::ToolbarView,
    narrow: Cell<bool>,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    /// The empty inbox in season: the scene and its line.
    zero: super::seasonal::Page,
    /// Whether the person's holiday is on, for the empty inbox.
    season: Cell<Option<mailrs_client::seasonal::Holiday>>,
    /// The empty list is the inbox's: the one that gets the scene.
    zero_inbox: Cell<bool>,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    view: gtk::ListView,
    scroller: gtk::ScrolledWindow,
    pull: Rc<pull::Pull>,
    more: gtk::Button,
    reading: Rc<RefCell<Vec<Rc<Reading>>>>,
    kept: RefCell<Kept>,
    shown: Rc<RefCell<Shown>>,
    /// Tells the focus handler that brings Tab to the open conversation's
    /// row that the list moved the focus itself, which stays where it is.
    steered: Rc<Cell<bool>>,
    /// Asks the window for the next page, as scrolling to the end does.
    on_more: RefCell<Option<Rc<dyn Fn()>>>,
    /// Puts the dragged rows on a bundle's topic, from a drop on any line
    /// of it, or takes them off theirs, from a drop outside every bundle.
    on_topic_drop: RefCell<Option<Box<PutInTopic>>>,
    /// The rows of the drag in progress.
    dragged: Rc<RefCell<Vec<Row>>>,
    show_accounts: Rc<Cell<bool>>,
    show_folders: Rc<Cell<bool>>,
    folders: Rc<RefCell<Folders>>,
    appearance: Rc<Cell<Appearance>>,
    /// The local day the on-screen dates were drawn against. A slow tick
    /// compares against this and notices midnight passing while the list
    /// stays open.
    day: Cell<chrono::NaiveDate>,
    /// Lower-case VIP addresses; their rows get a star.
    vips: Rc<RefCell<HashSet<String>>>,
    /// Conversations with a task still open, which get the task mark.
    tasked: Rc<RefCell<HashSet<(AccountId, String)>>>,
    /// Contact photos, read as rows ask for them. None, or none on disk
    /// while contacts are off, and rows show no face at all.
    photos: Rc<RefCell<Option<Rc<ContactPhotos>>>>,
    /// Sender logos, drawn where a contact has no photo.
    logos: Rc<RefCell<Option<Rc<Logos>>>>,
    /// The row widgets the list made, which it recycles as it scrolls.
    made: Rc<RefCell<Vec<glib::WeakRef<ThreadRow>>>>,
    /// Draws one row for the item it holds.
    bind: Rc<dyn Fn(&gtk::ListItem)>,
    muted: Cell<bool>,
    navigation: RefCell<Navigation>,
    /// The menu a right click on a row opens. It has no model until the
    /// window hands over the conversation's own through `set_row_menu`.
    row_popover: gtk::PopoverMenu,
    /// The row under the pointer and the buttons it shows.
    pointed: Rc<pointed::Pointed>,
}

impl ThreadList {
    pub fn new(
        on_select: impl Fn(Picked) + 'static,
        on_search: impl Fn(String) + 'static,
    ) -> Rc<ThreadList> {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::MultiSelection::new(Some(store.clone()));
        let show_accounts = Rc::new(Cell::new(true));
        let show_folders: Rc<Cell<bool>> = Rc::default();
        let folders: Rc<RefCell<Folders>> = Rc::default();
        let state = Rc::new(RefCell::new(Shown {
            bundling: Some(TopicSpan::Nearby),
            ..Shown::default()
        }));
        // The lines a bundle adds reach the list through this, which is
        // filled in once the list exists.
        let me: Rc<RefCell<std::rc::Weak<ThreadList>>> = Rc::default();
        let handlers = {
            let (toggle, jump) = (Rc::clone(&me), Rc::clone(&me));
            Handlers {
                toggle: Rc::new(move |at| {
                    if let Some(list) = toggle.borrow().upgrade() {
                        list.toggle_at(at as usize);
                    }
                }),
                jump: Rc::new(move |at, way| {
                    if let Some(list) = jump.borrow().upgrade() {
                        list.jump_from(at as usize, way);
                    }
                }),
            }
        };
        let row_popover = gtk::PopoverMenu::from_model(None::<&gio::MenuModel>);
        super::name_menu_items(&row_popover);
        row_popover.set_has_arrow(false);
        row_popover.set_halign(gtk::Align::Start);
        let dragged: Rc<RefCell<Vec<Row>>> = Rc::new(RefCell::new(Vec::new()));
        let made: Rc<RefCell<Vec<glib::WeakRef<ThreadRow>>>> = Rc::default();
        let factory = gtk::SignalListItemFactory::new();
        let making = Rc::clone(&made);
        let (all, drag_rows, picked) = (Rc::clone(&state), Rc::clone(&dragged), selection.clone());
        let menu = row_popover.clone();
        let pointed = Rc::new(pointed::Pointed::new(Rc::clone(&state)));
        let (row_acts, redrawn) = (pointed.acts(), Rc::clone(&pointed));
        let me_for_drops = Rc::clone(&me);
        factory.connect_setup(move |_, item| {
            let me = &me_for_drops;
            let item = item
                .downcast_ref::<gtk::ListItem>()
                .expect("list items are ListItems");
            // A slot holds a row and a bundle's line, and shows the one
            // its item calls for.
            let slot = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .css_classes(["list-slot"])
                .build();
            let row = ThreadRow::default();
            row.set_item(item);
            making.borrow_mut().push(row.downgrade());
            context_menu(&row, item, &picked, &menu);
            pointed::wire(&row, &all, &row_acts);
            // Dragging a selected row takes the whole selection along.
            let source = gtk::DragSource::new();
            source.set_actions(gdk::DragAction::MOVE);
            let counted = Rc::clone(&drag_rows);
            let (list_item, all, taken_rows, picked) = (
                item.clone(),
                Rc::clone(&all),
                Rc::clone(&drag_rows),
                picked.clone(),
            );
            source.connect_prepare(move |_, _, _| {
                let position = list_item.position();
                let shown = all.borrow();
                let taken: Vec<Row> = if picked.is_selected(position) {
                    (0..shown.items.len() as u32)
                        .filter(|p| picked.is_selected(*p))
                        .filter_map(|p| shown.row_at(p as usize).map(Rc::clone))
                        .collect()
                } else {
                    shown
                        .row_at(position as usize)
                        .map(Rc::clone)
                        .into_iter()
                        .collect()
                };
                if taken.is_empty() {
                    return None;
                }
                *taken_rows.borrow_mut() = taken;
                Some(gdk::ContentProvider::for_value(&DRAG_MAIL.to_value()))
            });
            source.connect_drag_begin(move |source, drag| {
                let count = counted.borrow().len();
                let label = gtk::Label::builder()
                    .label(count.to_string())
                    .css_classes(["drag-badge"])
                    .build();
                let icon = gtk::DragIcon::for_drag(drag);
                icon.set_child(Some(&label));
                source.set_icon(None::<&gdk::Paintable>, 0, 0);
            });
            row.add_controller(source);
            slot.append(&row);
            slot.append(&BundleLine::new(item, handlers.clone()));
            slot.add_controller(drop_target(item, me));
            item.set_child(Some(&slot));
        });
        let appearance = Rc::new(Cell::new((
            mailrs_client::settings::PreviewLines::Two,
            mailrs_client::settings::ListDensity::Comfortable,
            true,
            false,
            true,
            false,
        )));
        let row_appearance = Rc::clone(&appearance);
        let list_width: Rc<Cell<i32>> = Rc::default();
        let row_width = Rc::clone(&list_width);
        let shown = Rc::clone(&show_accounts);
        let (mixed, filed) = (Rc::clone(&show_folders), Rc::clone(&folders));
        let vips: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));
        let starred_people = Rc::clone(&vips);
        let tasked: Rc<RefCell<HashSet<(AccountId, String)>>> = Rc::default();
        let with_tasks = Rc::clone(&tasked);
        let photos: Rc<RefCell<Option<Rc<ContactPhotos>>>> = Rc::default();
        let faces = Rc::clone(&photos);
        let logos: Rc<RefCell<Option<Rc<Logos>>>> = Rc::default();
        let row_logos = Rc::clone(&logos);
        let reading: Rc<RefCell<Vec<Rc<Reading>>>> = Rc::default();
        let pending_reads = Rc::clone(&reading);
        let bind: Rc<dyn Fn(&gtk::ListItem)> = Rc::new(move |item| {
            let (Some(slot), Some(object)) = (
                item.child(),
                item.item().and_downcast::<glib::BoxedAnyObject>(),
            ) else {
                return;
            };
            let (Some(row), Some(line)) = (
                slot.first_child().and_downcast::<ThreadRow>(),
                slot.last_child().and_downcast::<BundleLine>(),
            ) else {
                return;
            };
            let band = match &*object.borrow::<Item>() {
                Item::Row(_, band) => *band,
                Item::Line(_, _, band) => Some(*band),
            };
            band_later(item, &slot, &object, band);
            let stored = match &*object.borrow::<Item>() {
                Item::Row(thread, _) => Rc::clone(thread),
                Item::Line(kind, shown, _) => {
                    row.set_visible(false);
                    line.set_visible(true);
                    item.set_selectable(false);
                    line.bind(kind, shown);
                    return;
                }
            };
            row.set_visible(true);
            line.set_visible(false);
            item.set_selectable(true);
            let mut thread = Cow::Borrowed(stored.as_ref());
            if pending_reads
                .borrow()
                .iter()
                .any(|read| reads_row(&read.target, &thread))
            {
                thread.to_mut().unread = false;
            }
            // The face the row shows: on a Follow Up or Outbox row, the
            // recipient's, not the sender's own.
            let sender = super::thread_row::person(&thread).1.to_lowercase();
            let vip = starred_people.borrow().contains(&sender);
            let (lines, density, bold, bold_senders, show_avatars, show_protection) =
                row_appearance.get();
            let contacts = faces.borrow().clone();
            // Asked even while the column is hidden: a logo in the cache
            // is what brings the column. Show Avatars off asks nothing.
            let logos = row_logos
                .borrow()
                .clone()
                .filter(|logos| show_avatars && logos.enabled());
            let logo = logos
                .as_ref()
                .and_then(|l| l.texture(&sender, crate::logos::passed(thread.security)));
            let column = crate::logos::column(
                show_avatars,
                contacts.as_ref().is_some_and(|c| c.any()),
                logos.as_ref().is_some_and(|l| l.any()),
            );
            let photo = contacts
                .as_ref()
                .filter(|_| column)
                .and_then(|faces| faces.texture(&sender))
                .or(logo);
            let avatar = match (column, &photo) {
                (false, _) => Avatar::Hidden,
                (true, Some(photo)) => Avatar::Photo(photo),
                (true, None) => Avatar::Initials,
            };
            let task = with_tasks
                .borrow()
                .contains(&(thread.account_id, thread.id.clone()));
            let places = match mixed.get() {
                true => filed.borrow().of(&thread),
                false => Vec::new(),
            };
            row.bind(&thread, shown.get(), vip, avatar, show_protection, &places);
            row.set_task(task);
            row.set_list_width(row_width.get());
            row.set_appearance(&thread, lines, density, bold, bold_senders);
            redrawn.drawn(&row, &thread);
        });
        let binds = Rc::clone(&bind);
        factory.connect_bind(move |_, item| {
            let item = item
                .downcast_ref::<gtk::ListItem>()
                .expect("list items are ListItems");
            binds(item);
        });
        let view = gtk::ListView::builder()
            .model(&selection)
            .factory(&factory)
            .css_classes(["navigation-sidebar", "thread-list"])
            .single_click_activate(false)
            // One Tab stop for the whole list: Tab and Shift+Tab leave it,
            // and the arrows, Home, End, Page Up and Page Down move
            // between rows, opening each as before.
            .tab_behavior(gtk::ListTabBehavior::Item)
            .build();
        view.add_controller(menu_keys());
        // Set by a click in the list, or by the list moving the focus
        // itself, so the focus that arrives is left where it lands.
        let steered = Rc::new(Cell::new(false));
        land_on_selection(&view, &selection, Rc::clone(&steered));
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&view)
            .build();
        // The scroller gives the list the position it follows.
        pointed.follow(&view);
        // A compact row sizes its sender from the list's width, one width
        // for every row, so the rows tell the list's width to the rows made.
        // The scroller's adjustment says when that width changes, which a
        // tick callback would ask the frame clock for at every frame.
        if let Some(adjustment) = view.hadjustment() {
            let (shared, rows_made) = (Rc::clone(&list_width), Rc::clone(&made));
            adjustment.connect_page_size_notify(move |adjustment| {
                let width = adjustment.page_size() as i32;
                if width != shared.replace(width) {
                    for row in rows_made.borrow().iter().filter_map(|row| row.upgrade()) {
                        row.set_list_width(width);
                    }
                }
            });
        }
        row_popover.set_parent(&scroller);
        let popover = row_popover.clone();
        scroller.connect_destroy(move |_| popover.unparent());
        let empty = adw::StatusPage::builder()
            .icon_name("penguin-mail-inbox-symbolic")
            .title(gettext("No Mail"))
            .build();
        empty.add_css_class("compact");
        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&scroller, Some("list"));
        stack.add_named(&empty, Some("empty"));
        let zero = super::seasonal::Page::new(super::seasonal::Words::Zero);
        stack.add_named(&zero.widget, Some("zero"));
        stack.add_named(&spinner, Some("loading"));

        let search_entry = gtk::SearchEntry::builder()
            // The two search terms are Gmail's own and stay in English.
            .placeholder_text(gettext("Search mail, e.g. from:ann has:attachment"))
            .hexpand(true)
            .build();
        let search_bar = gtk::SearchBar::builder()
            .child(
                &adw::Clamp::builder()
                    .maximum_size(520)
                    .child(&search_entry)
                    .build(),
            )
            .show_close_button(false)
            .build();
        search_bar.connect_entry(&search_entry);

        // "All Inboxes" leads the list column, with the unread count and
        // category under it, both flush left where the chips and the rows
        // start. `adw::WindowTitle` centres its two labels on each other
        // and in the bar, so two plain labels stand in for it.
        let title = gtk::Label::builder()
            .label(gettext("All Inboxes"))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["title"])
            .build();
        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .visible(false)
            .css_classes(["subtitle"])
            .build();
        let titles = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Start)
            .css_classes(["list-header-title"])
            .build();
        titles.append(&title);
        titles.append(&subtitle);
        let sidebar_button = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text(gettext("Show Mailboxes"))
            .visible(false)
            .build();
        let compose_button = gtk::Button::builder()
            .icon_name("mail-message-new-symbolic")
            .tooltip_text(gettext("New Message (C)"))
            .action_name("win.compose")
            .build();
        let search_button = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(gettext("Search (/)"))
            .build();
        let group_button = adw::SplitButton::builder()
            .icon_name("penguin-mail-bundle-symbolic")
            .tooltip_text(gettext("Group by Topic"))
            .dropdown_tooltip(gettext("Choose How to Group"))
            .popover(&topic_spans())
            .action_name("win.group-topics")
            .build();
        search_button
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .sync_create()
            .build();
        // The tooltips already say what these do; the spoken name takes
        // the words and leaves the keys to a property of their own.
        super::name(&search_entry, &gettext("Search mail"));
        super::name(&sidebar_button, &gettext("Show Mailboxes"));
        super::name(&group_button, &gettext("Group by Topic"));
        super::name_arrow(
            &group_button,
            &gettext("Choose How to Group"),
            &gettext("Draws mail of one topic together in the list"),
        );
        for button in [
            compose_button.upcast_ref::<gtk::Widget>(),
            search_button.upcast_ref(),
        ] {
            let tip = button.tooltip_text().unwrap_or_default();
            super::name_with_shortcut(button, &tip);
        }
        let header = adw::HeaderBar::builder().show_title(false).build();
        header.pack_start(&sidebar_button);
        header.pack_start(&titles);
        header.pack_end(&compose_button);
        header.pack_end(&search_button);
        let bell = super::notices::Bell::new();
        header.pack_end(&bell.button);
        let filters = filters::Filters::new();
        header.pack_end(&filters.button);
        let sorting = Rc::new(sort::Sorting::new());
        header.pack_end(&sorting.button);
        header.pack_end(&group_button);

        // Named, so a GTK theme can reach the slot without counting the
        // top bars.
        let categories_slot = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["categories-slot"])
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&categories_slot);
        toolbar.add_top_bar(&search_bar);
        toolbar.add_top_bar(&bell.cards);
        // A page can contain only replies to one conversation, leaving
        // no scrollbar. Keep the next server page reachable by a button.
        let more = gtk::Button::builder()
            .label(gettext("More"))
            .halign(gtk::Align::Center)
            .margin_top(6)
            .margin_bottom(6)
            .visible(false)
            .build();
        super::name(&more, &gettext("More"));
        stack.set_vexpand(true);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let pull = pull::Pull::new(&stack, &scroller);
        content.append(&pull.widget);
        content.append(&more);
        toolbar.set_content(Some(&content));
        let tools = gtk::Box::builder()
            .spacing(6)
            .valign(gtk::Align::Center)
            .build();
        let bottom = gtk::CenterBox::builder()
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .start_widget(&tools)
            .build();
        toolbar.add_bottom_bar(&bottom);
        toolbar.set_reveal_bottom_bars(false);
        let page = adw::NavigationPage::builder()
            .title(gettext("Mail"))
            .tag("list")
            .child(&toolbar)
            .build();

        let list = Rc::new(ThreadList {
            page,
            sidebar_button,
            search_button,
            filters,
            sorting,
            group_button,
            categories_slot,
            bell,
            search_entry,
            search_bar,
            title,
            subtitle,
            header,
            compose_button,
            bottom,
            tools,
            toolbar,
            narrow: Cell::new(false),
            stack,
            empty,
            zero,
            season: Cell::new(None),
            zero_inbox: Cell::new(false),
            store,
            selection,
            view,
            scroller,
            pull,
            more,
            reading,
            kept: RefCell::new(Kept::default()),
            shown: state,
            steered,
            on_more: RefCell::new(None),
            on_topic_drop: RefCell::new(None),
            dragged,
            show_accounts,
            show_folders,
            folders,
            appearance,
            day: Cell::new(chrono::Local::now().date_naive()),
            vips,
            tasked,
            photos,
            logos,
            made,
            bind,
            muted: Cell::new(false),
            navigation: RefCell::new(Navigation::default()),
            row_popover,
            pointed,
        });
        *me.borrow_mut() = Rc::downgrade(&list);
        // A row's date says "Yesterday", a weekday or a date only for
        // the day it was drawn. A list left open past midnight redraws its
        // rows when the local day changes; a minute's poll also catches a
        // clock moved by hand. Seconds, not millis, so GLib can batch this
        // with the other slow timers.
        let weak = Rc::downgrade(&list);
        glib::timeout_add_seconds_local(60, move || match weak.upgrade() {
            Some(list) => {
                list.roll_day(chrono::Local::now().date_naive());
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        // A search's subtitle is its query, which the open entry already
        // shows; it comes back when the entry closes.
        let weak = Rc::downgrade(&list);
        list.search_bar
            .connect_search_mode_enabled_notify(move |_| {
                if let Some(list) = weak.upgrade() {
                    list.show_subtitle();
                }
            });
        let weak = Rc::downgrade(&list);
        list.search_entry.connect_changed(move |_| {
            if let Some(list) = weak.upgrade() {
                list.show_subtitle();
            }
        });
        let weak = Rc::downgrade(&list);
        list.selection.connect_selection_changed(move |_, _, _| {
            let Some(list) = weak.upgrade() else { return };
            if list.muted.get() {
                return;
            }
            list.navigation
                .borrow_mut()
                .selected(list.single_position());
            list.drop_lines_from_selection();
            list.drop_kept_if_left();
            let keys = list.selected_keys();
            list.shown.borrow_mut().kept.extend(keys);
            on_select(list.picked());
        });
        list.search_entry.connect_activate(move |entry| {
            let query = entry.text().trim().to_string();
            if !query.is_empty() {
                on_search(query);
            }
        });
        list
    }

    pub fn set_pull_to_refresh(&self, enabled: bool) {
        self.pull.set_enabled(enabled);
    }

    pub fn set_title(&self, title: &str, subtitle: &str) {
        self.pull.reset();
        self.title.set_label(title);
        self.subtitle.set_label(subtitle);
        self.show_subtitle();
        self.page.set_title(title);
    }

    /// Shows the subtitle when the layout has room for it and it says
    /// something the search entry under it does not. The subtitle hangs
    /// 7 px below the header bar (style.css, `.list-header-title`), into
    /// room the chips leave under it. A mailbox with no chips keeps that
    /// room empty, so a banner or the first row under the header does not
    /// cover the subtitle.
    pub(crate) fn show_subtitle(&self) {
        let layout = super::narrow_header::header_layout(self.narrow.get());
        let query = self.search_entry.text();
        let searching = self.search_bar.is_search_mode().then_some(query.as_str());
        let shows = subtitle_shows(layout.subtitle, &self.subtitle.label(), searching);
        self.subtitle.set_visible(shows);
        self.categories_slot
            .set_height_request(if shows { 7 } else { 0 });
    }

    /// Lays the header out for a phone or for a wider window. On a phone
    /// the unread line goes, the title shrinks a step, and New Message
    /// moves to a bar at the foot of the list with its name beside the
    /// icon.
    pub fn set_narrow(&self, narrow: bool) {
        if self.narrow.replace(narrow) == narrow {
            return;
        }
        let focus = self.focused();
        let layout = super::narrow_header::header_layout(narrow);
        self.show_subtitle();
        match layout.small_title {
            true => self.title.add_css_class("small"),
            false => self.title.remove_css_class("small"),
        }
        // With no line under it, the title sits level with the buttons.
        if let Some(titles) = self.title.parent() {
            match layout.subtitle {
                true => titles.remove_css_class("alone"),
                false => titles.add_css_class("alone"),
            }
            titles.set_valign(match layout.subtitle {
                true => gtk::Align::Start,
                false => gtk::Align::Center,
            });
        }
        if layout.new_below {
            self.header.remove(&self.compose_button);
            let content = adw::ButtonContent::builder()
                .icon_name("mail-message-new-symbolic")
                .label(gettext("New Message"))
                .build();
            self.compose_button.set_child(Some(&content));
            for class in ["suggested-action", "pill", "bottom-new"] {
                self.compose_button.add_css_class(class);
            }
            self.bottom.set_center_widget(Some(&self.compose_button));
        } else {
            self.bottom.set_center_widget(None::<&gtk::Widget>);
            self.compose_button
                .set_icon_name("mail-message-new-symbolic");
            for class in ["suggested-action", "pill", "bottom-new"] {
                self.compose_button.remove_css_class(class);
            }
            // New sits at the outer end with Search, Filters, Sort and Group
            // by Topic inside it, so those and the bell come off and go back
            // after New.
            self.header.remove(&self.search_button);
            self.header.remove(&self.bell.button);
            self.header.remove(&self.filters.button);
            self.header.remove(&self.sorting.button);
            self.header.remove(&self.group_button);
            self.header.pack_end(&self.compose_button);
            self.header.pack_end(&self.search_button);
            self.header.pack_end(&self.bell.button);
            self.header.pack_end(&self.filters.button);
            self.header.pack_end(&self.sorting.button);
            self.header.pack_end(&self.group_button);
        }
        self.toolbar.set_reveal_bottom_bars(layout.new_below);
        self.focus_again(focus);
    }

    fn focused(&self) -> Option<gtk::Widget> {
        self.toolbar.root()?.focus()
    }

    /// Gives the keyboard focus back to `before` if moving it took it away.
    fn focus_again(&self, before: Option<gtk::Widget>) {
        if let Some(before) = before
            && self.focused().as_ref() != Some(&before)
        {
            before.grab_focus();
        }
    }

    /// Moves Sort and Filter to the bottom bar in a window too narrow for
    /// them beside the title and the window's buttons. Only a narrow list
    /// ([`Self::set_narrow`]) shows that bar.
    pub fn set_tight(&self, tight: bool) {
        let (sort, filter) = (&self.sorting.button, &self.filters.button);
        if tight == (sort.parent().as_ref() == Some(self.tools.upcast_ref())) {
            return;
        }
        let focus = self.focused();
        if tight {
            self.header.remove(sort);
            self.header.remove(filter);
            for button in [sort, filter] {
                button.add_css_class("flat");
                self.tools.append(button);
            }
        } else {
            for button in [sort, filter] {
                button.remove_css_class("flat");
                self.tools.remove(button);
            }
            self.header.pack_end(filter);
            self.header.pack_end(sort);
        }
        self.focus_again(focus);
    }

    pub fn set_show_accounts(&self, show: bool) {
        if self.show_accounts.replace(show) != show {
            // Rebind every row so account dots appear or disappear.
            self.rebind();
        }
    }

    /// Has each row say which folder its mail is in, for a list that mixes
    /// them.
    pub fn set_show_folders(&self, show: bool) {
        if self.show_folders.replace(show) != show {
            self.rebind();
        }
    }

    /// The accounts' folders as their labels now name them.
    pub fn set_folders(&self, folders: Folders) {
        // A rename leaves the rows as they were, so only a rebind draws it.
        let changed = *self.folders.borrow() != folders;
        if changed {
            self.folders.replace(folders);
            self.rebind();
        }
    }

    /// Draws every row again, for example after account colours change.
    /// Only the rows the list has made are drawn now; the rest read the
    /// same settings when they scroll into view.
    pub fn rebind(&self) {
        self.redraw_made(true, |_| true);
    }

    /// Clears the dot as soon as the body is shown, even if the account
    /// is still waiting to write the flag. Fresh rows use the same mark.
    pub fn begin_read(&self, target: Target) -> Rc<Reading> {
        let original = self
            .shown
            .borrow()
            .rows
            .iter()
            .filter(|row| reads_row(&target, row))
            .cloned()
            .collect();
        let reading = Rc::new(Reading { target, original });
        self.reading.borrow_mut().push(Rc::clone(&reading));
        self.redraw_made(false, |row| reads_row(&reading.target, row));
        reading
    }

    /// Keeps a successful read visible while the list refresh is queued.
    /// A replacement row already has its own status, which may be newer.
    pub fn end_read(&self, reading: &Rc<Reading>, succeeded: bool) {
        self.reading
            .borrow_mut()
            .retain(|held| !Rc::ptr_eq(held, reading));
        if succeeded {
            self.update_rows(|row| {
                if !reading.original.iter().any(|old| Rc::ptr_eq(old, row)) {
                    return false;
                }
                Rc::make_mut(row).unread = false;
                true
            });
        }
        self.redraw_made(false, |row| reads_row(&reading.target, row));
    }

    /// Draws the rows of `read` as read, where they stand.
    pub fn show_read(&self, read: &[Target]) {
        self.update_rows(|row| {
            let reads = read.iter().any(|target| reads_row(target, row));
            if reads {
                Rc::make_mut(row).unread = false;
            }
            reads
        });
        self.redraw_made(false, |row| read.iter().any(|target| covers(target, row)));
    }

    /// Draws the rows' dates again when `today` differs from the day they
    /// were drawn for. Returns whether the dates were redrawn.
    fn roll_day(&self, today: chrono::NaiveDate) -> bool {
        if self.day.get() == today {
            return false;
        }
        self.day.set(today);
        self.rebind();
        true
    }

    /// Hands the list the contact photos its rows show. A photo not read
    /// yet arrives later, and only the rows showing that person are drawn
    /// again.
    pub fn set_photos(self: &Rc<Self>, photos: Rc<ContactPhotos>) {
        let list = Rc::downgrade(self);
        photos.on_texture(move |addresses| match list.upgrade() {
            Some(list) => {
                list.photos_arrived(addresses);
                true
            }
            None => false,
        });
        *self.photos.borrow_mut() = Some(photos);
        self.rebind();
    }

    /// Hands the list the sender logos its rows show where a contact has
    /// no photo. A logo not read yet arrives later and the rows are drawn
    /// again.
    pub fn set_logos(self: &Rc<Self>, logos: Rc<Logos>) {
        let list = Rc::downgrade(self);
        // A logo arriving can bring the avatar column, so every row is
        // drawn again, not only the ones from that domain.
        logos.on_texture(move |_| match list.upgrade() {
            Some(list) => {
                list.rebind();
                true
            }
            None => false,
        });
        *self.logos.borrow_mut() = Some(logos);
        self.rebind();
    }

    /// Draws every row again after the photos on disk changed: contacts
    /// loaded, or were turned off.
    pub fn photos_changed(&self) {
        self.rebind();
    }

    /// Draws again the rows on screen whose person's photo just arrived.
    fn photos_arrived(&self, addresses: &[String]) {
        self.redraw_made(false, |thread| {
            let person = super::thread_row::person(thread).1;
            addresses.iter().any(|a| a.eq_ignore_ascii_case(person))
        });
    }

    /// Draws again the rows the list made whose thread `which` accepts,
    /// and every bundle's line when `lines` asks for them too.
    fn redraw_made(&self, lines: bool, which: impl Fn(&ThreadSummary) -> bool) {
        let rows: Vec<ThreadRow> = {
            let mut made = self.made.borrow_mut();
            made.retain(|row| row.upgrade().is_some());
            made.iter().filter_map(|row| row.upgrade()).collect()
        };
        for row in rows {
            let Some(item) = row.item() else { continue };
            let showing = item
                .item()
                .and_downcast::<glib::BoxedAnyObject>()
                .is_some_and(|object| match &*object.borrow::<Item>() {
                    Item::Row(thread, _) => which(thread),
                    Item::Line(..) => lines,
                });
            if showing {
                (self.bind)(&item);
            }
        }
    }

    pub fn set_appearance(
        &self,
        lines: mailrs_client::settings::PreviewLines,
        density: mailrs_client::settings::ListDensity,
        bold: bool,
        bold_senders: bool,
        show_avatars: bool,
        show_protection: bool,
    ) {
        let appearance = (
            lines,
            density,
            bold,
            bold_senders,
            show_avatars,
            show_protection,
        );
        if self.appearance.replace(appearance) != appearance {
            self.rebind();
        }
    }

    /// Checks the viewport rather than all bound rows, which GTK also keeps offscreen.
    pub fn connect_previews(
        self: &Rc<Self>,
        visible: impl Fn(Vec<mailrs_domain::Target>) + 'static,
    ) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            let Some(list) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let targets = list.visible_previews();
            visible(targets);
            glib::ControlFlow::Continue
        });
    }

    fn visible_previews(&self) -> Vec<mailrs_domain::Target> {
        if self.appearance.get().0 == mailrs_client::settings::PreviewLines::None
            || !self.view.is_mapped()
        {
            return Vec::new();
        }
        let mut visible = Vec::new();
        for row in self.made.borrow().iter().filter_map(|row| row.upgrade()) {
            let Some(bounds) = row.compute_bounds(&self.scroller) else {
                continue;
            };
            if bounds.width() <= 0.0
                || bounds.height() <= 0.0
                || bounds.y() >= self.scroller.height() as f32
                || bounds.y() + bounds.height() <= 0.0
            {
                continue;
            }
            let Some(object) = row
                .item()
                .and_then(|item| item.item())
                .and_downcast::<glib::BoxedAnyObject>()
            else {
                continue;
            };
            if let Item::Row(thread, _) = &*object.borrow::<Item>()
                && thread.snippet.is_empty()
                && !thread.scheduled
            {
                visible.push((bounds.y(), mailrs_domain::Target::for_preview(thread)));
            }
        }
        visible.sort_by(|a, b| a.0.total_cmp(&b.0));
        visible.into_iter().map(|(_, target)| target).collect()
    }

    pub fn preview_arrived(&self, target: &mailrs_domain::Target, text: &str) {
        if text.is_empty() {
            return;
        }
        self.update_rows(|row| {
            if Target::for_preview(row) != *target || !row.snippet.is_empty() {
                return false;
            }
            Rc::make_mut(row).snippet = text.to_string();
            true
        });
        self.redraw_made(false, |row| Target::for_preview(row) == *target);
    }

    /// Changes row data in place, in the rows and in the items that show
    /// them, rather than through a splice, so the selection and the scroll
    /// stay where they are.
    fn update_rows(&self, update: impl Fn(&mut Row) -> bool) {
        let mut shown = self.shown.borrow_mut();
        for row in shown.rows.iter_mut() {
            update(row);
        }
        for (index, item) in shown.items.iter_mut().enumerate() {
            let Item::Row(row, _) = item else { continue };
            if update(row)
                && let Some(object) = self
                    .store
                    .item(index as u32)
                    .and_downcast::<glib::BoxedAnyObject>()
            {
                *object.borrow_mut::<Item>() = item.clone();
            }
        }
    }

    /// Marks the rows of these conversations as having an open task.
    pub fn set_tasked(&self, tasked: HashSet<(AccountId, String)>) {
        if *self.tasked.borrow() != tasked {
            *self.tasked.borrow_mut() = tasked;
            self.rebind();
        }
    }

    /// Marks rows from these addresses as VIP mail.
    pub fn set_vips(&self, vips: HashSet<String>) {
        if *self.vips.borrow() != vips {
            *self.vips.borrow_mut() = vips;
            self.rebind();
        }
    }

    /// The rows loaded so far, for asking the mailbox for the page after
    /// them. The mailbox may hold more.
    pub fn loaded(&self) -> mailrs_sync::Loaded {
        mailrs_sync::Loaded::rows(&self.shown.borrow().rows)
    }

    /// Runs `more` near the list's end or when the reader asks for the
    /// next server page with the button, even when no scrollbar is needed,
    /// and when a jump to a topic's next place needs rows not loaded yet.
    pub fn connect_more(&self, more: impl Fn() + 'static) {
        let more: Rc<dyn Fn()> = Rc::new(more);
        *self.on_more.borrow_mut() = Some(Rc::clone(&more));
        let clicked = Rc::clone(&more);
        self.more.connect_clicked(move |_| clicked());
        self.scroller
            .vadjustment()
            .connect_value_changed(move |adjustment| {
                let seen = adjustment.value() + adjustment.page_size();
                if adjustment.upper() - seen < adjustment.page_size() {
                    more();
                }
            });
    }

    /// Says whether the mailbox has rows past the last one loaded, where
    /// a topic may show again.
    pub fn set_more(&self, more: bool) {
        let changed = {
            let mut shown = self.shown.borrow_mut();
            let changed = shown.more != more;
            shown.more = more;
            if !more {
                shown.jump = None;
            }
            changed
        };
        if changed {
            self.relayout();
        }
    }

    /// Shows Group by Topic pressed or not. A split button's main half is
    /// a plain button, so the look comes from the stylesheet and a screen
    /// reader hears the pressed state set here.
    pub fn show_grouping(&self, on: bool) {
        match on {
            true => self.group_button.add_css_class("pressed"),
            false => self.group_button.remove_css_class("pressed"),
        }
        let pressed = match on {
            true => gtk::AccessibleTristate::True,
            false => gtk::AccessibleTristate::False,
        };
        let mut child = self.group_button.first_child();
        while let Some(widget) = child {
            if widget.is::<gtk::Button>() {
                widget.update_state(&[gtk::accessible::State::Pressed(pressed)]);
            }
            child = widget.next_sibling();
        }
    }

    /// Gathers rows into bundles over `span`, or not at all: a search
    /// lists its hits as they come.
    pub fn set_bundling(&self, span: Option<TopicSpan>) {
        let changed = std::mem::replace(&mut self.shown.borrow_mut().bundling, span) != span;
        if changed {
            self.relayout();
        }
    }

    /// Forgets which bundles were open and which read rows they kept, as
    /// the list turns to another mailbox.
    pub fn forget_bundles(&self) {
        let mut shown = self.shown.borrow_mut();
        shown.opened.clear();
        shown.kept.clear();
        shown.jump = None;
    }

    /// Runs `put` with a bundle's topic when rows are dropped on it; it
    /// says whether it took them.
    pub fn connect_topic_drop(&self, put: impl Fn(Option<String>) -> bool + 'static) {
        *self.on_topic_drop.borrow_mut() = Some(Box::new(put));
    }

    pub fn show_loading(&self) {
        self.pull.reset();
        self.more.set_visible(false);
        self.stack.set_visible_child_name("loading");
    }

    /// A grouped or filtered page may be too short to scroll, so its
    /// next page must also be reachable by a button.
    pub fn show_more(&self, more: bool) {
        self.more.set_visible(more);
    }

    /// The line under the empty list's title, saying what fills the
    /// mailbox; empty for none.
    pub fn set_empty_description(&self, description: &str) {
        self.empty
            .set_description((!description.is_empty()).then_some(description));
    }

    /// Updates the list with one splice, keeping the selected rows selected
    /// when they are still present.
    pub fn set_rows(&self, rows: Vec<Row>, empty_title: &str, empty_icon: &str) {
        let keys = self.selected_keys();
        let (rows, was_empty) = {
            let mut kept = self.kept.borrow_mut();
            let shown = self.shown.borrow();
            let (rows, restored) = with_kept(
                rows,
                &shown.rows,
                kept.key.as_ref(),
                &keys,
                self.sorting.get(),
            );
            kept.restored = restored;
            (rows, shown.rows.is_empty())
        };
        self.shown.borrow_mut().rows = rows;
        self.relayout();
        self.pointed.look_again();
        self.empty.set_title(empty_title);
        self.empty.set_icon_name(Some(empty_icon));
        let now_empty = self.shown.borrow().rows.is_empty();
        self.zero_inbox.set(is_inbox_zero(empty_title));
        let page = if !now_empty {
            "list"
        } else if self.season.get().is_some() && self.zero_inbox.get() {
            "zero"
        } else {
            "empty"
        };
        // The burst marks the moment the inbox empties, not each refresh
        // of one that already is.
        if page == "zero"
            && inbox_emptied(was_empty, now_empty, self.zero_inbox.get())
            && self.stack.visible_child_name().as_deref() == Some("list")
        {
            self.zero.burst();
        }
        self.stack.set_visible_child_name(page);
    }

    /// Dresses the empty inbox for `holiday`, or strips it.
    pub fn set_season(&self, holiday: Option<mailrs_client::seasonal::Holiday>, motion: bool) {
        self.season.set(holiday);
        self.zero.set(holiday, motion);
        if self.stack.visible_child_name().as_deref() != Some("list")
            && self.stack.visible_child_name().as_deref() != Some("loading")
        {
            let zero = holiday.is_some() && self.zero_inbox.get();
            self.stack
                .set_visible_child_name(if zero { "zero" } else { "empty" });
        }
    }

    /// Adds a page of older rows at the end, leaving the selection alone.
    /// A bundle near the end may gather some of them.
    pub fn append(&self, rows: Vec<Row>) {
        if rows.is_empty() {
            self.continue_jump();
            return;
        }
        self.shown.borrow_mut().rows.extend(rows);
        self.relayout();
        self.stack.set_visible_child_name("list");
        self.continue_jump();
    }

    /// Lays the rows out again and brings the model to the new layout in
    /// one splice, keeping the selected rows selected.
    fn relayout(&self) {
        let keys = self.selected_keys();
        let threaded;
        let (old, new) = {
            let mut shown = self.shown.borrow_mut();
            threaded = shown.rows.first().is_none_or(|r| r.message_id.is_none());
            let layout = match shown.bundling {
                Some(span) => {
                    let reach = reach(&shown.rows, span);
                    bundles::lay_out(&shown.rows, &reach, &shown.opened, &shown.kept)
                }
                None => bundles::flat(shown.rows.len()),
            };
            let items = items_of(&shown.rows, &layout, threaded, shown.more);
            shown.layout = layout;
            let old = std::mem::replace(&mut shown.items, items.clone());
            (old, items)
        };
        self.muted.set(true);
        let at_top = self.scroller.vadjustment().value() <= 0.5;
        // The row the keyboard is on, which holding the view still may move
        // the focus off for the change, and which takes it back after.
        let focused = self
            .focus_in_list()
            .then(|| self.focused_position())
            .flatten()
            .and_then(|at| match old.get(at)? {
                Item::Row(row, _) => Some(key(row)),
                Item::Line(..) => None,
            });
        // Only what changed is spliced, last first, so the items between
        // two changes stay the same objects and GTK keeps the view on them.
        let changes = edits(&old, &new);
        // The edits come last first, so the topmost change is the last.
        let top = changes.last();
        let keep_top = top.is_some_and(|top| top.keeps_top(at_top));
        let held = top.and_then(|top| self.hold_view_above(top.position as usize, &changes));
        for change in changes {
            let added: Vec<glib::BoxedAnyObject> = new[change.added]
                .iter()
                .map(|item| glib::BoxedAnyObject::new(item.clone()))
                .collect();
            self.store.splice(change.position, change.removed, &added);
        }
        // The list keeps its first visible row in view, which pushes
        // new mail above the top; scroll back so it shows.
        if keep_top {
            self.view.scroll_to(0, gtk::ListScrollFlags::NONE, None);
        }
        self.reselect(&keys);
        self.navigation.borrow_mut().position = self.single_position();
        self.muted.set(false);
        if let Some(wanted) = focused {
            self.refocus(&new, &wanted);
        }
        if let Some((position, was)) = held {
            self.put_back(position, was);
        }
        let landing = self.shown.borrow_mut().landing.take();
        if let Some(landing) = landing {
            self.land_focus(&landing);
        }
    }

    /// Opens or closes the bundle whose line is at `position`. Its
    /// header's item stays as it was, so the view stays on it.
    fn toggle_at(&self, position: usize) {
        {
            let mut shown = self.shown.borrow_mut();
            // A bundle of one always shows its row; there is nothing to
            // open or fold.
            let Some(bundle) = shown.bundle_at(position).filter(|b| b.members.len() > 1) else {
                return;
            };
            let (topic, members) = (bundle.topic.clone(), bundle.members.clone());
            let Shown {
                opened, rows, kept, ..
            } = &mut *shown;
            opened.toggle(&topic, rows, &members, kept);
        }
        self.relayout();
    }

    /// Readies the focus for `rows` leaving their topic. The row that was
    /// its bundle's newest stays where it is, since the bundle sat at its
    /// place, so the focus stays on it; any other row goes back to its own
    /// place in the list, likely off screen, so the focus stays on the
    /// bundle it left, whose header the view keeps.
    pub fn leaving_topic(&self, rows: &[Row]) {
        let mut shown = self.shown.borrow_mut();
        let Some(first) = rows.first() else { return };
        let wanted = key(first);
        let Some(index) = shown.rows.iter().position(|r| key(r) == wanted) else {
            return;
        };
        let landing = shown
            .layout
            .bundles
            .iter()
            .find(|b| b.members.contains(&index))
            .map(|bundle| match bundle.members.first() == Some(&index) {
                true => Landing::Row(wanted.clone()),
                false => Landing::Bundle(bundle.topic.clone(), key(&shown.rows[bundle.members[0]])),
            });
        shown.landing = landing;
    }

    /// Gives the keyboard focus back to the row `wanted`, wherever `items`
    /// now put it. Holding the view still across a change moves the focus
    /// off a row below the change, and GTK may hold the focus to a place
    /// in the list rather than to the row there, so after a row above it
    /// leaves, as when mail is deleted and the list moves on, the focus
    /// would sit on another row than the one open. A row that left keeps
    /// the focus where the change put it.
    fn refocus(&self, items: &[Item], wanted: &Key) {
        let Some(at) = items
            .iter()
            .position(|item| matches!(item, Item::Row(row, _) if key(row) == *wanted))
        else {
            return;
        };
        if self.focused_position() == Some(at) {
            return;
        }
        match self.item_widget(at) {
            Some(widget) => {
                self.steered.set(true);
                widget.grab_focus();
            }
            None => self
                .view
                .scroll_to(at as u32, gtk::ListScrollFlags::FOCUS, None),
        }
    }

    /// Puts the focus where `landing` says, when the keyboard is in the
    /// list and the item is on screen; nothing scrolls.
    fn land_focus(&self, landing: &Landing) {
        let in_list = self.focus_in_list();
        if !in_list {
            return;
        }
        let position = {
            let shown = self.shown.borrow();
            match landing {
                Landing::Row(wanted) => shown
                    .rows
                    .iter()
                    .position(|r| key(r) == *wanted)
                    .and_then(|row| shown.layout.entry_of_row(row)),
                Landing::Bundle(topic, member) => shown.bundle_holding(topic, member).map(|b| b.at),
            }
        };
        if let Some(widget) = position.and_then(|p| self.item_widget(p)) {
            self.steered.set(true);
            widget.grab_focus();
        }
    }

    /// Keeps the view where it is across `changes`, whose topmost one
    /// starts at `top`, and answers the item on screen just above it and
    /// where it sits, for [`ThreadList::put_back`] to hold it there.
    ///
    /// GTK holds the view on the item that has the list's focus, whether
    /// or not the keyboard is in the list. When a change takes that item
    /// away, GTK holds the same place in the list instead, which by then
    /// belongs to another item; and an item below a change stays still
    /// while the rows above it grow or shrink. Either way the rows the
    /// person was looking at move. So a keyboard focus in the list goes
    /// first to the item just above the topmost change, which no change
    /// moves; a focus elsewhere in the window stays where it is, and the
    /// measured item is put back where it was once GTK has laid the list
    /// out again.
    fn hold_view_above(
        &self,
        top: usize,
        changes: &[mailrs_client::diff::Splice],
    ) -> Option<(usize, f32)> {
        let above = top.checked_sub(1)?;
        let widget = self.item_widget(above)?;
        let was = self.top_of(&widget)?;
        let in_list = self.focus_in_list();
        let focused = self.focused_position();
        let touched = focused.is_some_and(|f| {
            f >= top
                || changes
                    .iter()
                    .any(|c| f >= c.position as usize && f < (c.position + c.removed) as usize)
        });
        if in_list && touched {
            self.steered.set(true);
            widget.grab_focus();
        }
        Some((above, was))
    }

    /// Scrolls so the item at `position` sits at `was` again once GTK has
    /// laid the list out after a change.
    fn put_back(&self, position: usize, was: f32) {
        let (list, scroller) = (self.view.downgrade(), self.scroller.downgrade());
        self.view.add_tick_callback(move |_, _| {
            let (Some(list), Some(scroller)) = (list.upgrade(), scroller.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            let now = item_at(&list, position)
                .and_then(|w| w.compute_point(&scroller, &graphene::Point::zero()));
            if let Some(now) = now {
                let moved = f64::from(now.y() - was);
                if moved.abs() >= 1.0 {
                    let adjustment = scroller.vadjustment();
                    adjustment.set_value(adjustment.value() + moved);
                }
            }
            glib::ControlFlow::Break
        });
    }

    /// Where `widget` sits in the scrolled window, from its top.
    fn top_of(&self, widget: &gtk::Widget) -> Option<f32> {
        widget
            .compute_point(&self.scroller, &graphene::Point::zero())
            .map(|p| p.y())
    }

    /// Whether the keyboard focus is in the list: on a row, or on the
    /// scrolled window around it, where it goes back to when the row menu,
    /// which belongs to that window, closes.
    fn focus_in_list(&self) -> bool {
        let scroller = self.scroller.upcast_ref::<gtk::Widget>();
        self.view
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| &focus == scroller || focus.is_ancestor(scroller))
    }

    /// The position of the item the list's focus is on.
    fn focused_position(&self) -> Option<usize> {
        self.view.focus_child().and_then(|item| position_in(&item))
    }

    /// The widget GTK shows the item at `position` in, while it is on
    /// screen.
    fn item_widget(&self, position: usize) -> Option<gtk::Widget> {
        item_at(&self.view, position)
    }

    /// Goes from the bundle whose line is at `position` to the place its
    /// topic shows next above (`way` -1) or below (1). Below, when no
    /// loaded row has the topic, the list loads more rows and looks again.
    fn jump_from(&self, position: usize, way: i32) {
        let (target, waiting) = {
            let shown = self.shown.borrow();
            let Some(bundle) = shown.bundle_at(position) else {
                return;
            };
            let target = match way < 0 {
                true => bundle.earlier,
                false => bundle.later,
            };
            let first = key(&shown.rows[bundle.members[0]]);
            (target, (bundle.topic.clone(), first))
        };
        match target {
            Some(target) => self.land_on(target),
            None if way > 0 && self.shown.borrow().more => {
                let (topic, first) = waiting;
                self.shown.borrow_mut().jump = Some((topic, first, JUMP_PAGES));
                self.ask_more();
            }
            None => {}
        }
    }

    /// After a page arrives, finishes a jump down that waited for it, or
    /// asks for another page while it may.
    fn continue_jump(&self) {
        let Some((topic, first, pages)) = self.shown.borrow_mut().jump.take() else {
            return;
        };
        let (target, more) = {
            let shown = self.shown.borrow();
            let target = shown.bundle_holding(&topic, &first).and_then(|b| b.later);
            (target, shown.more)
        };
        match target {
            Some(target) => self.land_on(target),
            None if more && pages > 1 => {
                self.shown.borrow_mut().jump = Some((topic, first, pages - 1));
                self.ask_more();
            }
            None => {}
        }
    }

    fn ask_more(&self) {
        let more = self.on_more.borrow().clone();
        if let Some(more) = more {
            more();
        }
    }

    /// Scrolls to the item at `position` and puts the focus on it.
    fn land_on(&self, position: usize) {
        self.view
            .scroll_to(position as u32, gtk::ListScrollFlags::FOCUS, None);
    }

    /// What a drop at `position` does with the dragged rows: puts them on
    /// the topic of the bundle there, any line of it, or takes them off
    /// their topics on a row outside every bundle. `None` refuses the
    /// drop: rows already on that topic, or rows on no topic dropped
    /// outside a bundle.
    fn drop_choice(&self, position: usize) -> Option<Option<String>> {
        let shown = self.shown.borrow();
        let dragged = self.dragged.borrow();
        if dragged.is_empty() {
            return None;
        }
        match shown.bundle_of(position) {
            Some(bundle) => {
                let topic = &bundle.topic;
                let all_there = dragged.iter().all(|row| {
                    row.topics
                        .iter()
                        .any(|t| mailrs_domain::topic::same(t, topic))
                });
                (!all_there).then(|| Some(topic.clone()))
            }
            None => dragged
                .iter()
                .any(|row| !row.topics.is_empty())
                .then_some(None),
        }
    }

    /// Lights up where a drop at `position` lands: the whole bundle there,
    /// or the one row outside every bundle.
    fn show_drop(&self, position: usize) {
        self.clear_drop();
        let positions: Vec<usize> = {
            let shown = self.shown.borrow();
            match shown.bundle_index(position) {
                Some(bundle) => (0..shown.layout.entries.len())
                    .filter(|p| shown.bundle_index(*p) == Some(bundle))
                    .collect(),
                None => vec![position],
            }
        };
        for position in positions {
            if let Some(widget) = self.item_widget(position) {
                widget.add_css_class("drop-here");
            }
        }
    }

    fn clear_drop(&self) {
        let mut child = self.view.first_child();
        while let Some(widget) = child {
            widget.remove_css_class("drop-here");
            child = widget.next_sibling();
        }
    }

    /// Hands the dragged rows to what a drop at `position` does.
    fn dropped_on(&self, position: usize) -> bool {
        self.clear_drop();
        let Some(choice) = self.drop_choice(position) else {
            return false;
        };
        match self.on_topic_drop.borrow().as_ref() {
            Some(put) => put(choice),
            None => false,
        }
    }

    /// Takes the lines a bundle adds out of the selection, which a range
    /// or Select All sweeps up along with the rows.
    fn drop_lines_from_selection(&self) {
        let lines: Vec<u32> = {
            let shown = self.shown.borrow();
            self.positions()
                .into_iter()
                .filter(|p| shown.layout.row_at(*p).is_none())
                .map(|p| p as u32)
                .collect()
        };
        if lines.is_empty() {
            return;
        }
        self.muted.set(true);
        for position in lines {
            self.selection.unselect_item(position);
        }
        self.muted.set(false);
    }

    /// Puts fresh rows in place of the ones belonging to `changed` threads.
    /// Rows that came back keep the list in its sort order; the rest drop out.
    /// Which fresh rows belong below the last one loaded is the list
    /// feed's call (`ListFeed::place`), made before they get here.
    pub fn replace_threads(&self, changed: &[(AccountId, String)], fresh: Vec<ThreadSummary>) {
        let touched = |row: &ThreadSummary| {
            changed
                .iter()
                .any(|(account_id, id)| *account_id == row.account_id && *id == row.id)
        };
        let mut rows: Vec<Row> = self
            .shown
            .borrow()
            .rows
            .iter()
            .filter(|row| !touched(row))
            .map(Rc::clone)
            .collect();
        let sort = self.sorting.get();
        for row in fresh {
            let row = Rc::new(row);
            let at = rows.partition_point(|held| sort.cmp(held, &row).is_lt());
            rows.insert(at, row);
        }
        let title = self.empty.title().to_string();
        let icon = self
            .empty
            .icon_name()
            .map(|i| i.to_string())
            .unwrap_or_default();
        self.set_rows(rows, &title, &icon);
    }

    /// The keys of the selected rows, read off the items the model holds
    /// now. The rows may already be the next ones, as when `set_rows` has
    /// stored them and the layout has not caught up, and a position read
    /// through them would name whatever row took that place.
    fn selected_keys(&self) -> HashSet<Key> {
        let shown = self.shown.borrow();
        self.positions()
            .into_iter()
            .filter_map(|p| match shown.items.get(p)? {
                Item::Row(row, _) => Some(key(row)),
                Item::Line(..) => None,
            })
            .collect()
    }

    /// Selects exactly the rows whose keys are in `keys`, in one change to
    /// the selection rather than one per row.
    fn reselect(&self, keys: &HashSet<Key>) {
        let shown = self.shown.borrow();
        let selected = gtk::Bitset::new_empty();
        for position in positions_of(&shown, keys) {
            selected.add(position);
        }
        let every = gtk::Bitset::new_range(0, shown.items.len() as u32);
        self.selection.set_selection(&selected, &every);
    }

    /// The selected positions, in order, read off the selection itself
    /// rather than asked of every row.
    fn positions(&self) -> Vec<usize> {
        let selected = self.selection.selection();
        match gtk::BitsetIter::init_first(&selected) {
            Some((rest, first)) => std::iter::once(first)
                .chain(rest)
                .map(|p| p as usize)
                .collect(),
            None => Vec::new(),
        }
    }

    fn single_position(&self) -> Option<usize> {
        let selected = self.selection.selection();
        (selected.size() == 1).then(|| selected.minimum() as usize)
    }

    /// How many rows are selected.
    pub fn selected_count(&self) -> usize {
        let shown = self.shown.borrow();
        self.positions()
            .into_iter()
            .filter(|p| shown.layout.row_at(*p).is_some())
            .count()
    }

    pub fn picked(&self) -> Picked {
        let mut picked = self.selected_rows();
        match picked.len() {
            0 => Picked::None,
            1 => Picked::One(picked.remove(0)),
            _ => Picked::Many(picked),
        }
    }

    pub fn selected_rows(&self) -> Vec<Row> {
        let shown = self.shown.borrow();
        self.positions()
            .into_iter()
            .filter_map(|p| shown.row_at(p).map(Rc::clone))
            .collect()
    }

    /// Selects a row alone: the thread's first row, or the given message's
    /// row. A closed bundle that hides it opens.
    pub fn select(&self, account_id: AccountId, thread_id: &str, message_id: Option<&str>) {
        let found = self.shown.borrow().rows.iter().position(|t| {
            t.account_id == account_id
                && t.id == thread_id
                && message_id.is_none_or(|m| t.message_id.as_deref() == Some(m))
        });
        let Some(row) = found else {
            return;
        };
        let hiding = self
            .shown
            .borrow()
            .layout
            .hiding(row)
            .map(|b| (b.topic.clone(), b.members.clone()));
        if let Some((topic, members)) = hiding {
            {
                let mut shown = self.shown.borrow_mut();
                let Shown {
                    opened, rows, kept, ..
                } = &mut *shown;
                opened.toggle(&topic, rows, &members, kept);
            }
            self.relayout();
        }
        let position = self.shown.borrow().layout.entry_of_row(row);
        if let Some(position) = position {
            // Restoring or advancing the selection is not a navigation gesture.
            self.navigation.borrow_mut().position = Some(position);
            self.selection.select_item(position as u32, true);
            self.view
                .scroll_to(position as u32, gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// The position of the row with the keyboard focus, if it has one. A
    /// bundle's line in focus is no row.
    fn focused_row(&self) -> Option<u32> {
        row_in(&self.view.focus_child()?)?.position()
    }

    /// Selects the row in focus, which opens it, or keeps the selected
    /// one. Says whether a row is selected.
    pub fn open_focused(&self) -> bool {
        if let Some(position) = self.focused_row() {
            self.selection.select_item(position, true);
        }
        !self.selection.selection().is_empty()
    }

    /// Adds the row in focus to the selection, or takes it out.
    pub fn toggle_focused(&self) {
        let Some(position) = self.focused_row() else {
            return;
        };
        if self.selection.is_selected(position) {
            self.selection.unselect_item(position);
        } else {
            self.selection.select_item(position, false);
        }
    }

    /// Puts the keyboard focus back on the selected row, once the list is
    /// on screen again after a conversation stacked over it.
    pub fn focus_selected(&self) {
        let (view, chosen) = (self.view.downgrade(), self.selection.selection());
        if chosen.is_empty() {
            return;
        }
        glib::idle_add_local_once(move || {
            if let Some(view) = view.upgrade() {
                view.scroll_to(chosen.minimum(), gtk::ListScrollFlags::FOCUS, None);
            }
        });
    }

    pub fn unselect(&self) {
        self.muted.set(true);
        self.selection.unselect_all();
        *self.navigation.borrow_mut() = Navigation::default();
        self.muted.set(false);
    }

    pub fn select_all(&self) {
        self.selection.select_all();
    }

    /// Moves to the row `delta` rows away from the last selected one and
    /// opens it, passing over the lines bundles add.
    pub fn step(&self, delta: i32) {
        let next = {
            let shown = self.shown.borrow();
            let rows: Vec<usize> = (0..shown.items.len())
                .filter(|p| shown.layout.row_at(*p).is_some())
                .collect();
            let Some(last) = rows.len().checked_sub(1) else {
                return;
            };
            let at = match self.positions().last() {
                None => 0,
                Some(&current) => {
                    let here = rows.partition_point(|p| *p < current) as i64;
                    (here + delta as i64).clamp(0, last as i64) as usize
                }
            };
            rows[at]
        };
        self.selection.select_item(next as u32, true);
        self.view
            .scroll_to(next as u32, gtk::ListScrollFlags::FOCUS, None);
    }

    /// The row to open once the selected rows leave, following navigation
    /// when requested and falling back to the other side at the list edge.
    pub fn neighbour_of_selected(&self, follow_direction: bool) -> Option<ThreadSummary> {
        let selected = self.selection.selection();
        if selected.is_empty() {
            return None;
        }
        let shown = self.shown.borrow();
        let rows: Vec<usize> = (0..shown.items.len())
            .filter(|p| shown.layout.row_at(*p).is_some())
            .collect();
        let first = rows.partition_point(|p| *p < selected.minimum() as usize);
        let last = rows
            .partition_point(|p| *p <= selected.maximum() as usize)
            .checked_sub(1)?;
        let at = neighbour(
            rows.len(),
            first,
            last,
            follow_direction && self.navigation.borrow().backwards,
        )?;
        shown.row_at(rows[at]).map(|row| (**row).clone())
    }

    /// Keeps only the rows `keep` accepts, leaving the rest selected as they were.
    pub fn retain(&self, keep: impl Fn(&ThreadSummary) -> bool) {
        let rows: Vec<Row> = self
            .shown
            .borrow()
            .rows
            .iter()
            .filter(|r| keep(r))
            .map(Rc::clone)
            .collect();
        // Mail that was deleted or moved goes even when it was kept.
        self.kept.borrow_mut().forget_unless_in(&rows);
        let title = self.empty.title().to_string();
        let icon = self
            .empty
            .icon_name()
            .map(|i| i.to_string())
            .unwrap_or_default();
        self.set_rows(rows, &title, &icon);
    }

    /// Keeps the selected row of `reading`, now read, in the list while an
    /// unread-only list would drop it, until the selection moves.
    pub fn keep_read(&self, reading: &Reading) {
        let selected = self.selected_keys();
        self.kept.borrow_mut().key = reading
            .original
            .iter()
            .map(|row| key(row))
            .find(|k| selected.contains(k));
    }

    /// The mailbox or its filter changed: nothing is kept any more.
    pub fn release_kept(&self) {
        *self.kept.borrow_mut() = Kept::default();
    }

    /// The selection moved off the kept row, so the list drops it if it
    /// no longer belongs.
    fn drop_kept_if_left(&self) {
        let Some(gone) = ({
            let kept = self.kept.borrow();
            let selected = self.selected_keys();
            kept.key
                .clone()
                .filter(|k| !selected.contains(k))
                .map(|k| (k, kept.restored))
        }) else {
            return;
        };
        *self.kept.borrow_mut() = Kept::default();
        if gone.1 {
            self.retain(|row| key(row) != gone.0);
        }
    }

    /// Runs `open` with a row that was double-clicked or activated with
    /// Enter. A bundle's line opens or closes the bundle instead.
    pub fn connect_open(self: &Rc<Self>, open: impl Fn(ThreadSummary) + 'static) {
        let weak = Rc::downgrade(self);
        self.view.connect_activate(move |_, position| {
            let Some(list) = weak.upgrade() else { return };
            let row = list
                .shown
                .borrow()
                .row_at(position as usize)
                .map(|row| (**row).clone());
            match row {
                Some(row) => open(row),
                None => list.toggle_at(position as usize),
            }
        });
    }

    /// Asks `offers` which buttons a row shows under the pointer, and
    /// runs `press` with the row whose button was clicked.
    pub fn connect_row_buttons(
        &self,
        offers: impl Fn(&ThreadSummary) -> RowButtons + 'static,
        press: impl Fn(&ThreadSummary, RowButton) + 'static,
    ) {
        self.pointed.connect(offers, press);
    }

    /// Runs `again` with the row a click lands on when it was already the
    /// one row picked. GTK changes no selection then, so nothing else
    /// hears of the click. The check waits until the list has handled the
    /// click, which may have picked another row after all.
    pub fn connect_picked_again(self: &Rc<Self>, again: impl Fn(ThreadSummary) + 'static) {
        let again = Rc::new(again);
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_PRIMARY)
            .build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let before: Rc<Cell<Option<Target>>> = Rc::default();
        let (weak, held) = (Rc::downgrade(self), Rc::clone(&before));
        click.connect_pressed(move |_, _, _, _| {
            let Some(list) = weak.upgrade() else { return };
            held.set(match list.picked() {
                Picked::One(row) => Some(Target::from_row(&row)),
                _ => None,
            });
        });
        let weak = Rc::downgrade(self);
        click.connect_released(move |_, _, _, _| {
            let Some(was) = before.take() else { return };
            let (weak, again) = (weak.clone(), Rc::clone(&again));
            glib::idle_add_local_once(move || {
                let Some(list) = weak.upgrade() else { return };
                if let Picked::One(row) = list.picked()
                    && Target::from_row(&row) == was
                {
                    again(Rc::unwrap_or_clone(row));
                }
            });
        });
        self.view.add_controller(click);
    }

    /// The rows of the last drag.
    pub fn dragged(&self) -> Vec<Row> {
        self.dragged.borrow().clone()
    }

    pub fn open_search(&self) {
        self.search_bar.set_search_mode(true);
        self.search_entry.grab_focus();
    }

    pub fn close_search(&self) {
        self.search_bar.set_search_mode(false);
    }

    pub fn search_open(&self) -> bool {
        self.search_bar.is_search_mode()
    }

    /// Makes `model` what a right click on a row offers. The conversation
    /// view owns the menu and its wording, so a row menu and More Actions
    /// never drift apart.
    pub fn set_row_menu(&self, model: &gio::MenuModel) {
        self.row_popover.set_menu_model(Some(model));
    }
}

/// Opens `popover` under the pointer on a right click or long press of
/// `row`, or at the row's corner from the keyboard. A click outside the
/// selection takes the row it landed on first, so the menu acts on what
/// the pointer is over rather than on whatever was selected before.
///
/// The popover belongs to the list rather than to the row. Taking a new
/// row opens its conversation, the list redraws, and a row can lose its
/// place on screen while the menu is up, which would take a menu of its
/// own down with it.
fn context_menu(
    row: &ThreadRow,
    item: &gtk::ListItem,
    selection: &gtk::MultiSelection,
    popover: &gtk::PopoverMenu,
) {
    let show: OpenMenu = {
        let (popover, item, selection) = (popover.clone(), item.clone(), selection.clone());
        let row = row.downgrade();
        Rc::new(move |at: Option<(f64, f64)>| {
            let (Some(row), Some(list)) = (row.upgrade(), popover.parent()) else {
                return;
            };
            let position = item.position();
            if position != gtk::INVALID_LIST_POSITION && !selection.is_selected(position) {
                selection.select_item(position, true);
            }
            let (x, y) = at.unwrap_or((16.0, 16.0));
            let Some(point) = row.compute_point(&list, &graphene::Point::new(x as f32, y as f32))
            else {
                return;
            };
            let point = gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
            let _ = safe_popup_at(&popover, &point);
        })
    };
    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    let open = Rc::clone(&show);
    click.connect_pressed(move |_, _, x, y| open(Some((x, y))));
    row.add_controller(click);
    let press = gtk::GestureLongPress::new();
    let open = Rc::clone(&show);
    press.connect_pressed(move |_, x, y| open(Some((x, y))));
    row.add_controller(press);
    row.set_menu(show);
}

/// Menu and Shift+F10 on the list, for the row with the focus. The focus
/// sits on the list item GTK wraps each row in, and the row is a child of
/// that item, so a key controller on the row would never see the key.
fn menu_keys() -> gtk::ShortcutController {
    let controller = gtk::ShortcutController::new();
    for keys in MENU_KEYS {
        let trigger = gtk::ShortcutTrigger::parse_string(keys);
        let action = gtk::CallbackAction::new(|list, _| {
            let opened = list
                .focus_child()
                .and_then(|item| row_in(&item))
                .is_some_and(|row| row.open_menu());
            match opened {
                true => glib::Propagation::Stop,
                false => glib::Propagation::Proceed,
            }
        });
        controller.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
    }
    controller
}

/// Moves the focus to the open conversation's row when Tab brings it
/// into the list, or to the first row when none is open (`entry`). GTK
/// would go back to the row the focus last left, which a reload or a
/// selection made elsewhere can leave somewhere else. A press in the list
/// brings the focus in to the row under the pointer, so that way in is
/// left alone.
fn land_on_selection(
    view: &gtk::ListView,
    selection: &gtk::MultiSelection,
    pressed: Rc<Cell<bool>>,
) {
    let press = gtk::GestureClick::builder().button(0).build();
    press.set_propagation_phase(gtk::PropagationPhase::Capture);
    let held = Rc::clone(&pressed);
    press.connect_pressed(move |_, _, _, _| held.set(true));
    // A press on a row's button brings no focus in. One that does has by
    // the time this runs.
    let held = Rc::clone(&pressed);
    press.connect_end(move |_, _| {
        let held = Rc::clone(&held);
        glib::idle_add_local_once(move || held.set(false));
    });
    view.add_controller(press);
    let focus = gtk::EventControllerFocus::new();
    let held = Rc::clone(&pressed);
    focus.connect_leave(move |_| held.set(false));
    let (list, selection) = (view.downgrade(), selection.clone());
    focus.connect_enter(move |_| {
        if pressed.replace(false) {
            return;
        }
        // The move waits for GTK to finish the focus change under way.
        let (list, selection) = (list.clone(), selection.clone());
        glib::idle_add_local_once(move || {
            let Some(list) = list.upgrade() else { return };
            let Some(row) = list.focus_child() else {
                return;
            };
            let focused = row_in(&row).and_then(|row| row.position());
            let chosen = selection.selection();
            let first = (!chosen.is_empty()).then(|| chosen.minimum());
            let held = focused.is_some_and(|at| chosen.contains(at));
            if let Some(to) = entry::landing(selection.n_items(), focused, held, first) {
                list.scroll_to(to, gtk::ListScrollFlags::FOCUS, None);
            }
        });
    });
    view.add_controller(focus);
}

/// The drop target on one item of the list, which asks the list what a
/// drop there does: put the dragged mail on the topic of the bundle the
/// item belongs to, take it off its topic on a row outside every bundle,
/// or nothing, which GTK then shows by refusing the drop.
fn drop_target(
    item: &gtk::ListItem,
    me: &Rc<RefCell<std::rc::Weak<ThreadList>>>,
) -> gtk::DropTarget {
    let target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
    let at = {
        let item = item.downgrade();
        move || {
            item.upgrade()
                .map(|i| i.position())
                .filter(|p| *p != gtk::INVALID_LIST_POSITION)
                .map(|p| p as usize)
        }
    };
    let list = {
        let me = Rc::clone(me);
        move || me.borrow().upgrade()
    };
    let (hover_at, hover_list) = (at.clone(), list.clone());
    let hover = move |_: &gtk::DropTarget, _: f64, _: f64| {
        let (Some(position), Some(list)) = (hover_at(), hover_list()) else {
            return gdk::DragAction::empty();
        };
        match list.drop_choice(position) {
            Some(_) => {
                list.show_drop(position);
                gdk::DragAction::MOVE
            }
            None => {
                list.clear_drop();
                gdk::DragAction::empty()
            }
        }
    };
    let hover_too = hover.clone();
    target.connect_enter(move |t, x, y| hover(t, x, y));
    target.connect_motion(move |t, x, y| hover_too(t, x, y));
    let leave_list = list.clone();
    target.connect_leave(move |_| {
        if let Some(list) = leave_list() {
            list.clear_drop();
        }
    });
    target.connect_drop(move |_, value, _, _| {
        value.get::<String>().is_ok_and(|v| v == DRAG_MAIL)
            && at()
                .zip(list())
                .is_some_and(|(position, list)| list.dropped_on(position))
    });
    target
}

/// The widget `view` shows the item at `position` in, while it is on
/// screen.
fn item_at(view: &gtk::ListView, position: usize) -> Option<gtk::Widget> {
    let mut child = view.first_child();
    while let Some(widget) = child {
        if position_in(&widget) == Some(position) {
            return Some(widget);
        }
        child = widget.next_sibling();
    }
    None
}

/// The position of the item shown in `wrapper`, the widget GTK wraps a
/// list item in: its slot holds the row first and the bundle's line last.
fn position_in(wrapper: &gtk::Widget) -> Option<usize> {
    let slot = wrapper.first_child()?;
    let line = slot.last_child().and_downcast::<BundleLine>();
    let row = slot.first_child().and_downcast::<ThreadRow>();
    line.filter(|l| l.is_visible())
        .and_then(|l| l.position())
        .or_else(|| row.and_then(|r| r.position()))
        .map(|p| p as usize)
}

/// The row inside the widget GTK wraps a list item in, when the item
/// shows a row: the wrapper holds the slot, and the slot the row first.
fn row_in(wrapper: &gtk::Widget) -> Option<ThreadRow> {
    wrapper
        .first_child()?
        .first_child()
        .and_downcast::<ThreadRow>()
        .filter(|row| row.is_visible())
}

/// The positions of the rows whose keys are in `keys`, in order.
fn positions_of(shown: &Shown, keys: &HashSet<Key>) -> Vec<u32> {
    if keys.is_empty() {
        return Vec::new();
    }
    // Borrowed keys, so a row is looked up without copying its ids.
    let wanted: HashSet<(AccountId, &str, Option<&str>)> = keys
        .iter()
        .map(|(account_id, id, message_id)| (*account_id, id.as_str(), message_id.as_deref()))
        .collect();
    shown
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| match item {
            Item::Row(row, _) => {
                wanted.contains(&(row.account_id, row.id.as_str(), row.message_id.as_deref()))
            }
            Item::Line(..) => false,
        })
        .map(|(p, _)| p as u32)
        .collect()
}

/// Whether the list header shows `subtitle`: the layout has room, it says
/// something, and it is not the query of a search whose entry is open
/// (`searching` holds the entry's text then).
fn subtitle_shows(room: bool, subtitle: &str, searching: Option<&str>) -> bool {
    room && !subtitle.is_empty() && searching.is_none_or(|query| query.trim() != subtitle.trim())
}

#[cfg(test)]
pub(crate) mod checks {
    use super::*;

    /// An open list on a quiet window asks the frame clock for nothing, so
    /// the app does not wake at every frame while nobody uses it.
    fn an_idle_list_does_not_wake_the_frame_clock() {
        let list = ThreadList::new(|_| {}, |_| {});
        let window = gtk::Window::builder()
            .default_width(400)
            .default_height(500)
            .child(&list.page)
            .build();
        window.present();
        let context = glib::MainContext::default();
        let spin = |millis: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(millis);
            while std::time::Instant::now() < end {
                while context.iteration(false) {}
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        spin(700);
        let clock = window
            .frame_clock()
            .expect("a presented window has a clock");
        let frames = Rc::new(Cell::new(0));
        let counted = Rc::clone(&frames);
        let handler = clock.connect_update(move |_| counted.set(counted.get() + 1));
        spin(1000);
        clock.disconnect(handler);
        assert!(
            frames.get() < 10,
            "an idle list ran {} frames in a second",
            frames.get()
        );
        window.close();
    }

    /// A window made narrow and wide again has its header's buttons where
    /// they were.
    fn the_header_gets_its_buttons_back_in_order() {
        let list = ThreadList::new(|_| {}, |_| {});
        let buttons = |root: &gtk::Widget| {
            let ours: [gtk::Widget; 5] = [
                list.compose_button.clone().upcast(),
                list.search_button.clone().upcast(),
                list.bell.button.clone().upcast(),
                list.filters.button.clone().upcast(),
                list.sorting.button.clone().upcast(),
            ];
            let (mut found, mut left) = (Vec::new(), vec![root.clone()]);
            while let Some(widget) = left.pop() {
                found.extend(ours.iter().position(|b| *b == widget));
                let mut child = widget.last_child();
                while let Some(widget) = child {
                    child = widget.prev_sibling();
                    left.push(widget);
                }
            }
            found
        };
        let window = gtk::Window::builder().child(&list.page).build();
        window.present();
        let on_sort = || list.sorting.button.focus_child().is_some();
        assert!(list.sorting.button.grab_focus() && on_sort());
        let header = list.header.upcast_ref::<gtk::Widget>();
        let wide = buttons(header);
        assert_eq!(wide.len(), 5);
        list.set_narrow(true);
        list.set_tight(true);
        assert_eq!(buttons(header), [2, 1]);
        assert_eq!(buttons(list.bottom.upcast_ref()), [4, 3, 0]);
        assert!(on_sort());
        list.set_tight(false);
        list.set_narrow(false);
        assert_eq!(buttons(header), wide);
        assert!(on_sort());
        window.close();
    }

    pub(crate) fn run() {
        an_idle_list_does_not_wake_the_frame_clock();
        the_header_gets_its_buttons_back_in_order();
        super::pointed::checks::a_double_click_trashes_one_row();
        super::pull::checks::run();
        crate::ui::thread_row::check_appearance();
        filters::check();
        let list = ThreadList::new(|_| {}, |_| {});
        let calls = Rc::new(Cell::new(0));
        let clicked = Rc::clone(&calls);
        list.connect_more(move || clicked.set(clicked.get() + 1));
        assert!(!list.more.is_visible());
        list.show_more(true);
        assert!(list.more.is_visible());
        assert_eq!(list.more.label().as_deref(), Some(gettext("More").as_str()));
        list.more.emit_clicked();
        assert_eq!(calls.get(), 1);
        let row = ThreadSummary {
            account_id: 1,
            id: "plans".into(),
            preview_message_id: Some("matching-message".into()),
            from: "Ann".into(),
            subject: "Project plans".into(),
            snippet: "The updated plans are ready.".into(),
            last_message_at: mailrs_sync::now_millis(),
            message_count: 25,
            unread: true,
            ..Default::default()
        };
        list.set_title("Work / Clients", "");
        list.set_rows(
            vec![Rc::new(row.clone())],
            "No Mail",
            "mail-unread-symbolic",
        );
        list.selection.select_item(0, false);
        let mut empty = row.clone();
        empty.snippet.clear();
        list.set_rows(vec![Rc::new(empty)], "No Mail", "mail-unread-symbolic");
        list.preview_arrived(&mailrs_domain::Target::for_preview(&row), "Fetched preview");
        assert_eq!(list.shown.borrow().rows[0].snippet, "Fetched preview");
        assert!(list.selection.is_selected(0));
        assert_eq!(
            list.store
                .item(0)
                .unwrap()
                .downcast::<glib::BoxedAnyObject>()
                .unwrap()
                .borrow::<Item>()
                .clone(),
            Item::Row(list.shown.borrow().rows[0].clone(), None)
        );

        list.selection.select_item(0, false);
        list.set_rows(
            vec![Rc::new(ThreadSummary {
                message_count: 50,
                ..row
            })],
            "No Mail",
            "mail-unread-symbolic",
        );
        assert!(list.selection.is_selected(0));
        if let Some(directory) = std::env::var_os("PENGUIN_MAIL_TEST_LIST_SHOTS") {
            save_shots(&list, std::path::Path::new(&directory));
        }
        list.unselect();
        list.set_rows(
            (0..5)
                .map(|n| {
                    Rc::new(ThreadSummary {
                        account_id: 1,
                        id: n.to_string(),
                        ..Default::default()
                    })
                })
                .collect(),
            "No Mail",
            "mail-unread-symbolic",
        );
        assert!(list.neighbour_of_selected(true).is_none());
        list.select(1, "4", None);
        list.step(-1);
        assert_eq!(list.neighbour_of_selected(true).unwrap().id, "2");
        assert_eq!(list.neighbour_of_selected(false).unwrap().id, "4");
        // Advancing after a deletion and refreshing the list preserve the gesture.
        list.select(1, "2", None);
        list.retain(|row| row.id != "3");
        assert_eq!(list.neighbour_of_selected(true).unwrap().id, "1");
        list.select(1, "1", None);
        list.retain(|row| row.id != "2");
        assert_eq!(list.neighbour_of_selected(true).unwrap().id, "0");
        // A refresh moves the selected row without inventing a navigation gesture.
        list.retain(|row| row.id != "0");
        assert!(list.navigation.borrow().backwards);
        assert_eq!(list.navigation.borrow().position, Some(0));
        assert_eq!(list.neighbour_of_selected(true).unwrap().id, "4");
        list.select(1, "4", None);
        assert!(
            list.navigation.borrow().backwards,
            "edge fallback keeps direction"
        );
        list.unselect();
        list.select(1, "1", None);
        assert!(
            !list.navigation.borrow().backwards,
            "a new mailbox starts down"
        );
        list.show_loading();
        assert!(!list.more.is_visible());
        // Dates are drawn against a day; the list must notice the day move.
        // The days are fixed, so the result does not depend on when this runs.
        let today = chrono::NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        list.day.set(today);
        assert!(
            !list.roll_day(today),
            "a list does not redraw for its own day"
        );
        let tomorrow = today + chrono::Duration::days(1);
        assert!(
            list.roll_day(tomorrow),
            "a day that passed must redraw the dates"
        );
        assert!(list.roll_day(today), "and so must a clock moved backwards");
        assert!(!list.roll_day(today), "but only once per day");
    }

    fn save_shots(list: &ThreadList, directory: &std::path::Path) {
        std::fs::create_dir_all(directory).unwrap();
        let navigation = adw::NavigationView::new();
        navigation.add(&list.page);
        let window = adw::Window::builder()
            .default_width(390)
            .default_height(640)
            .content(&navigation)
            .build();
        let style = adw::StyleManager::default();
        let previous = style.color_scheme();
        window.present();
        for (name, scheme) in [
            ("light", adw::ColorScheme::ForceLight),
            ("dark", adw::ColorScheme::ForceDark),
        ] {
            style.set_color_scheme(scheme);
            let wait = glib::MainLoop::new(None, false);
            let done = wait.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                done.quit()
            });
            wait.run();
            let paintable = gtk::WidgetPaintable::new(Some(&window));
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(
                &snapshot,
                f64::from(window.width()),
                f64::from(window.height()),
            );
            let texture = window
                .renderer()
                .unwrap()
                .render_texture(snapshot.to_node().unwrap(), None);
            texture
                .save_to_png(directory.join(format!("folder-more-{name}.png")))
                .unwrap();
        }
        window.close();
        style.set_color_scheme(previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> Row {
        Rc::new(ThreadSummary {
            account_id: 1,
            id: id.into(),
            ..ThreadSummary::default()
        })
    }

    fn unread_row(id: &str) -> Row {
        Rc::new(ThreadSummary {
            unread: true,
            ..(*row(id)).clone()
        })
    }

    fn keys(ids: &[&str]) -> HashSet<Key> {
        ids.iter().map(|id| key(&row(id))).collect()
    }

    fn ids(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn a_message_read_while_selected_stays_in_the_list() {
        let old = vec![unread_row("a"), unread_row("b")];
        let kept = key(&old[0]);
        let (rows, restored) = with_kept(
            vec![Rc::clone(&old[1])],
            &old,
            Some(&kept),
            &keys(&["a"]),
            Default::default(),
        );
        assert!(restored);
        assert_eq!(ids(&rows).len(), 2);
        assert!(rows.iter().all(|r| r.id != "a" || !r.unread));
    }

    #[test]
    fn a_message_read_goes_once_the_selection_moves() {
        let old = vec![unread_row("a"), unread_row("b")];
        let kept = key(&old[0]);
        let (rows, restored) = with_kept(
            vec![Rc::clone(&old[1])],
            &old,
            Some(&kept),
            &keys(&["b"]),
            Default::default(),
        );
        assert!(!restored);
        assert_eq!(ids(&rows), ["b"]);
    }

    #[test]
    fn a_message_that_matches_still_is_not_added_twice() {
        let old = vec![unread_row("a")];
        let kept = key(&old[0]);
        let (rows, restored) = with_kept(
            old.clone(),
            &old,
            Some(&kept),
            &keys(&["a"]),
            Default::default(),
        );
        assert!(!restored);
        assert_eq!(ids(&rows), ["a"]);
    }

    #[test]
    fn a_kept_message_that_is_deleted_goes_at_once() {
        let a = unread_row("a");
        let mut kept = Kept {
            key: Some(key(&a)),
            restored: true,
        };
        kept.forget_unless_in(&[unread_row("b")]);
        assert!(kept.key.is_none());
        let (rows, restored) = with_kept(
            vec![unread_row("b")],
            &[a, unread_row("b")],
            kept.key.as_ref(),
            &keys(&["a"]),
            Default::default(),
        );
        assert!(!restored);
        assert_eq!(ids(&rows), ["b"]);
    }

    #[test]
    fn nothing_is_kept_when_no_message_was_read() {
        let old = vec![unread_row("a")];
        let (rows, restored) = with_kept(Vec::new(), &old, None, &keys(&["a"]), Default::default());
        assert!(!restored);
        assert!(rows.is_empty());
    }

    #[test]
    fn a_pending_read_only_clears_the_dot_for_mail_it_covers() {
        let grouped = ThreadSummary {
            account_id: 1,
            id: "t".into(),
            unread: true,
            ..ThreadSummary::default()
        };
        let flat = ThreadSummary {
            message_id: Some("m".into()),
            ..grouped.clone()
        };
        let whole = Target::thread(1, "t");
        let one = Target::from_row(&flat);
        assert!(reads_row(&whole, &grouped));
        assert!(reads_row(&whole, &flat));
        assert!(reads_row(&one, &flat));
        assert!(!reads_row(&one, &grouped));
        assert!(!reads_row(&Target::thread(2, "t"), &grouped));
    }

    fn in_topic(id: &str, topic: &str, unread: bool) -> Row {
        Rc::new(ThreadSummary {
            account_id: 1,
            id: id.into(),
            unread,
            topics: vec![topic.into()],
            ..ThreadSummary::default()
        })
    }

    /// The list showing `rows`, bundled as the list bundles them.
    fn shown(rows: Vec<Row>, more: bool) -> Shown {
        let layout = bundles::lay_out(&rows, &bundles::NEARBY, &Opened::default(), &HashSet::new());
        let items = items_of(&rows, &layout, true, more);
        Shown {
            rows,
            layout,
            items,
            bundling: Some(TopicSpan::Nearby),
            more,
            ..Shown::default()
        }
    }

    #[test]
    fn a_selection_finds_its_rows_again_after_the_list_changes() {
        let rows: Vec<Row> = ["a", "b", "c", "d"].into_iter().map(row).collect();
        let keys: HashSet<Key> = [key(&rows[3]), key(&rows[1]), (1, "gone".into(), None)]
            .into_iter()
            .collect();
        let shown = shown(rows, false);
        assert_eq!(positions_of(&shown, &keys), [1, 3]);
        assert!(positions_of(&shown, &HashSet::new()).is_empty());
    }

    #[test]
    fn a_position_names_a_row_only_where_the_model_shows_one() {
        let rows = vec![
            in_topic("a", "Q3", true),
            row("b"),
            in_topic("c", "Q3", false),
        ];
        let keys: HashSet<Key> = rows.iter().map(|r| key(r)).collect();
        let shown = shown(rows, false);
        // Header, a, the trailer counting c, then b.
        assert_eq!(shown.items.len(), 4);
        assert!(matches!(&shown.items[0], Item::Line(Kind::Header, s, _) if s.count == 2));
        assert!(matches!(&shown.items[2], Item::Line(Kind::Trailer, s, _) if s.hidden == 1));
        assert_eq!(shown.row_at(1).map(|r| r.id.as_str()), Some("a"));
        assert!(shown.row_at(2).is_none(), "the trailer");
        assert_eq!(shown.bundle_at(2).map(|b| b.topic.as_str()), Some("Q3"));
        assert_eq!(positions_of(&shown, &keys), [1, 3], "c is hidden");
    }

    #[test]
    fn the_down_arrow_stays_on_while_more_rows_may_hold_the_topic() {
        let rows = vec![in_topic("a", "Q3", true), in_topic("b", "Q3", true)];
        let later = |shown: &Shown| match &shown.items[0] {
            Item::Line(Kind::Header, s, _) => s.later,
            other => panic!("{other:?}"),
        };
        assert!(!later(&shown(rows.clone(), false)));
        assert!(later(&shown(rows, true)));
    }

    #[test]
    fn fifteen_thousand_selected_rows_come_back_in_one_pass() {
        let rows: Vec<Row> = (0..15_000).map(|n| row(&format!("t{n}"))).collect();
        let keys: HashSet<Key> = rows[200..].iter().map(|r| key(r)).collect();
        let found = positions_of(&shown(rows, false), &keys);
        assert_eq!(found.len(), 14_800);
        assert_eq!(found.first(), Some(&200));
    }

    #[test]
    fn a_search_does_not_repeat_its_query_under_the_title() {
        assert!(!super::subtitle_shows(true, "hike", Some("hike ")));
        assert!(super::subtitle_shows(true, "hike", None));
        assert!(super::subtitle_shows(true, "19 unread", Some("hike")));
        assert!(!super::subtitle_shows(false, "19 unread", None));
        assert!(!super::subtitle_shows(true, "", None));
    }
}
