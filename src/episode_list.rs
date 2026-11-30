// SPDX-License-Identifier: GPL-3.0-or-later
//! Episode list that keeps one screen of row widgets and rebinds them.
//!
//! `GtkListView` in GTK 4.12 through 4.24 always materializes
//! `GTK_LIST_VIEW_MAX_LIST_ITEMS` (200) rows plus a few extra, even when the
//! viewport only fits about ten. Building and measuring that many episode
//! rows blocked the first paint of a long show for hundreds of milliseconds
//! on one core. This list stores every episode, but only the rows that cover
//! the viewport (plus a small buffer) exist as widgets.

use adw::prelude::*;
use gtk::gdk::Key;
use gtk::glib;
use lytt::model::EpisodeRef;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Fixed row height, in CSS pixels. Two lines of title plus the 48 px cover
/// fit inside it, so scrolling can map a position to an index without
/// measuring every episode.
pub const ROW_HEIGHT: i32 = 84;

/// How many recycled rows a viewport needs. Three extra cover the row above
/// the viewport and a little below it, so a one-row scroll does not show a gap.
pub fn slot_count_for(viewport: i32) -> usize {
    let viewport = if viewport > 0 { viewport } else { 720 };
    let count = (viewport / ROW_HEIGHT) as usize + 3;
    count.clamp(12, 48)
}

/// First episode index to bind so `slots` rows cover `scroll_y..scroll_y+viewport`.
///
/// The range is clamped at both ends of the list. One row of buffer sits
/// above the first visible row while the list is long enough.
pub fn first_visible_index(scroll_y: i32, _viewport: i32, n: usize, slots: usize) -> usize {
    if n == 0 || slots == 0 || ROW_HEIGHT <= 0 {
        return 0;
    }
    let first_row = (scroll_y.max(0) / ROW_HEIGHT) as usize;
    let buffered = first_row.saturating_sub(1);
    buffered.min(n.saturating_sub(slots))
}

fn content_height(n: usize) -> i32 {
    (n as i32).saturating_mul(ROW_HEIGHT).max(0)
}

type BuildRow = dyn Fn() -> gtk::Widget;
type BindRow = dyn Fn(&gtk::Widget, &EpisodeRef);
type UnbindRow = dyn Fn(&gtk::Widget);
type ActivateRow = dyn Fn(i64);

struct Strip {
    scroll: gtk::ScrolledWindow,
    fixed: gtk::Fixed,
    spacer: gtk::Box,
    rows: RefCell<Vec<gtk::Widget>>,
    episodes: RefCell<Vec<EpisodeRef>>,
    bound_first: Cell<usize>,
    bound_width: Cell<i32>,
    bound_slots: Cell<usize>,
    cursor: Cell<usize>,
    busy: Cell<bool>,
    /// Set when `set_episodes` replaces the vec, so the same scroll offset
    /// still rebinds played state and titles.
    dirty: Cell<bool>,
    build: RefCell<Option<Rc<BuildRow>>>,
    bind: RefCell<Option<Rc<BindRow>>>,
    unbind: RefCell<Option<Rc<UnbindRow>>>,
    activate: RefCell<Option<Rc<ActivateRow>>>,
}

impl Strip {
    fn layout(&self, force: bool) {
        if self.busy.replace(true) {
            return;
        }
        self.ensure_slots();
        let n = self.episodes.borrow().len();
        let width = self.scroll.width().max(0);
        let viewport = self.scroll.height().max(0);
        let slots = self.rows.borrow().len();
        let scroll_y = self.scroll.vadjustment().value() as i32;
        let first = first_visible_index(scroll_y, viewport, n, slots);
        let same = !force
            && !self.dirty.get()
            && first == self.bound_first.get()
            && width == self.bound_width.get()
            && slots == self.bound_slots.get();
        if !same {
            let focused = self.focused_index();
            self.rebind(first, width, n);
            self.bound_first.set(first);
            self.bound_width.set(width);
            self.bound_slots.set(slots);
            self.dirty.set(false);
            if let Some(index) = focused {
                self.focus_index(index);
            }
        }
        self.busy.set(false);
    }

    fn ensure_slots(&self) {
        // An empty list does not need row widgets yet. Continue, New and
        // Downloads all exist at startup; only the one being filled pays.
        if self.episodes.borrow().is_empty() {
            return;
        }
        let Some(build) = self.build.borrow().clone() else {
            return;
        };
        let want = slot_count_for(self.scroll.height());
        let mut rows = self.rows.borrow_mut();
        while rows.len() < want {
            let row = build();
            row.set_visible(false);
            self.fixed.put(&row, 0.0, 0.0);
            rows.push(row);
        }
    }

    fn rebind(&self, first: usize, width: i32, n: usize) {
        let height = content_height(n);
        self.spacer.set_size_request(1, height.max(1));
        let row_width = if width > 0 { width } else { 336 };
        let rows = self.rows.borrow();
        let episodes = self.episodes.borrow();
        let bind = self.bind.borrow().clone();
        let unbind = self.unbind.borrow().clone();
        for (slot, row) in rows.iter().enumerate() {
            let index = first + slot;
            row.set_size_request(row_width, ROW_HEIGHT);
            if index >= n {
                if let Some(unbind) = &unbind {
                    unbind(row);
                }
                row.set_visible(false);
                continue;
            }
            row.set_visible(true);
            self.fixed
                .move_(row, 0.0, (index as f64) * f64::from(ROW_HEIGHT as u16));
            row.set_widget_name(&episodes[index].id.to_string());
            if let Some(unbind) = &unbind {
                unbind(row);
            }
            if let Some(bind) = &bind {
                bind(row, &episodes[index]);
            }
        }
    }

    fn focused_index(&self) -> Option<usize> {
        let window = self.scroll.root()?.downcast::<gtk::Window>().ok()?;
        let focus = gtk::prelude::GtkWindowExt::focus(&window)?;
        let rows = self.rows.borrow();
        let first = self.bound_first.get();
        for (slot, row) in rows.iter().enumerate() {
            if focus == *row || focus.is_ancestor(row) {
                return Some(first + slot);
            }
        }
        None
    }

    fn focus_index(&self, index: usize) {
        let rows = self.rows.borrow();
        let first = self.bound_first.get();
        if index < first {
            return;
        }
        let slot = index - first;
        if let Some(row) = rows.get(slot) {
            row.grab_focus();
        }
    }

    fn move_cursor(&self, delta: isize) {
        let n = self.episodes.borrow().len();
        if n == 0 {
            return;
        }
        let next = (self.cursor.get() as isize + delta).clamp(0, n as isize - 1) as usize;
        self.cursor.set(next);
        self.reveal(next);
        self.layout(true);
        self.focus_index(next);
    }

    fn reveal(&self, index: usize) {
        let adj = self.scroll.vadjustment();
        let y = f64::from(content_height(index) as u32);
        let row = f64::from(ROW_HEIGHT as u16);
        let value = adj.value();
        let page = adj.page_size();
        if page <= 0.0 {
            return;
        }
        if y < value {
            adj.set_value(y);
        } else if y + row > value + page {
            adj.set_value((y + row - page).max(0.0));
        }
    }

    fn activate_cursor(&self) {
        let index = self.cursor.get();
        let id = self.episodes.borrow().get(index).map(|episode| episode.id);
        if let Some(id) = id
            && let Some(activate) = self.activate.borrow().clone()
        {
            activate(id);
        }
    }

    fn on_key(&self, key: Key) -> glib::Propagation {
        let n = self.episodes.borrow().len();
        let page = (self.scroll.height() / ROW_HEIGHT).max(1) as isize;
        match key {
            Key::Up | Key::KP_Up => self.move_cursor(-1),
            Key::Down | Key::KP_Down => self.move_cursor(1),
            Key::Page_Up | Key::KP_Page_Up => self.move_cursor(-page),
            Key::Page_Down | Key::KP_Page_Down => self.move_cursor(page),
            Key::Home | Key::KP_Home => {
                self.cursor.set(0);
                self.reveal(0);
                self.layout(true);
                self.focus_index(0);
            }
            Key::End | Key::KP_End => {
                if n > 0 {
                    let last = n - 1;
                    self.cursor.set(last);
                    self.reveal(last);
                    self.layout(true);
                    self.focus_index(last);
                }
            }
            Key::Return | Key::KP_Enter => {
                if self.focus_is_button() {
                    return glib::Propagation::Proceed;
                }
                self.activate_cursor();
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn focus_is_button(&self) -> bool {
        self.scroll
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok())
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
            .is_some_and(|focus| focus.is::<gtk::Button>())
    }
}

/// A scrolled episode list plus the empty-state stack around it.
///
/// Row widgets are built by the window (it owns covers and actions) and then
/// recycled. [`set_episodes`](EpisodeBoard::set_episodes) replaces the data
/// and rebinds only the visible slots.
#[derive(Clone)]
pub struct EpisodeBoard {
    stack: gtk::Stack,
    inner: Rc<Strip>,
}

impl EpisodeBoard {
    pub fn new(empty: &str) -> Self {
        let fixed = gtk::Fixed::new();
        let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        spacer.set_can_target(false);
        spacer.set_size_request(1, 1);
        fixed.put(&spacer, 0.0, 0.0);

        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_propagate_natural_height(false);
        scroll.set_propagate_natural_width(false);
        scroll.set_vexpand(true);
        scroll.set_hexpand(true);
        scroll.set_focusable(true);
        scroll.set_child(Some(&fixed));

        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(720);
        clamp.set_margin_top(6);
        clamp.set_margin_bottom(12);
        clamp.set_margin_start(12);
        clamp.set_margin_end(12);
        clamp.set_vexpand(true);
        clamp.set_child(Some(&scroll));

        let status = adw::StatusPage::new();
        status.set_title("Nothing here");
        status.set_description(Some(empty));
        status.set_icon_name(Some("io.github.isyourbrainfoss.Lytt-symbolic"));
        status.set_vexpand(true);

        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.add_named(&clamp, Some("list"));
        stack.add_named(&status, Some("empty"));
        // Blank until the rows arrive, so a deferred fill does not flash
        // "Nothing here" for a show that has episodes.
        stack.set_visible_child_name("list");

        let inner = Rc::new(Strip {
            scroll: scroll.clone(),
            fixed,
            spacer,
            rows: RefCell::new(Vec::new()),
            episodes: RefCell::new(Vec::new()),
            bound_first: Cell::new(usize::MAX),
            bound_width: Cell::new(-1),
            bound_slots: Cell::new(0),
            cursor: Cell::new(0),
            busy: Cell::new(false),
            dirty: Cell::new(false),
            build: RefCell::new(None),
            bind: RefCell::new(None),
            unbind: RefCell::new(None),
            activate: RefCell::new(None),
        });

        let adj_strip = inner.clone();
        scroll.vadjustment().connect_value_changed(move |_| {
            adj_strip.layout(false);
        });
        let size_strip = inner.clone();
        scroll.connect_notify_local(Some("height"), move |_, _| {
            size_strip.layout(false);
        });
        let width_strip = inner.clone();
        scroll.connect_notify_local(Some("width"), move |_, _| {
            width_strip.layout(false);
        });
        let keys = gtk::EventControllerKey::new();
        let key_strip = inner.clone();
        keys.connect_key_pressed(move |_, key, _, _| key_strip.on_key(key));
        scroll.add_controller(keys);

        Self { stack, inner }
    }

    pub fn stack(&self) -> gtk::Stack {
        self.stack.clone()
    }

    pub fn set_episodes(&self, episodes: Vec<EpisodeRef>) {
        let empty = episodes.is_empty();
        let height = content_height(episodes.len());
        let n = episodes.len();
        *self.inner.episodes.borrow_mut() = episodes;
        if self.inner.cursor.get() >= n {
            self.inner.cursor.set(0);
        }
        self.inner.dirty.set(true);
        self.inner.spacer.set_size_request(1, height.max(1));
        let adj = self.inner.scroll.vadjustment();
        let max = (f64::from(height as u32) - adj.page_size()).max(0.0);
        if adj.value() > max {
            adj.set_value(max);
        }
        self.inner.layout(true);
        self.stack
            .set_visible_child_name(if empty { "empty" } else { "list" });
    }

    pub fn episode_by_id(&self, id: i64) -> Option<EpisodeRef> {
        self.inner
            .episodes
            .borrow()
            .iter()
            .find(|episode| episode.id == id)
            .cloned()
    }

    /// Build, bind, and unbind callbacks. `build` runs once per recycled row.
    pub fn connect_rows(
        &self,
        build: impl Fn() -> gtk::Widget + 'static,
        bind: impl Fn(&gtk::Widget, &EpisodeRef) + 'static,
        unbind: impl Fn(&gtk::Widget) + 'static,
    ) {
        *self.inner.build.borrow_mut() = Some(Rc::new(build));
        *self.inner.bind.borrow_mut() = Some(Rc::new(bind));
        *self.inner.unbind.borrow_mut() = Some(Rc::new(unbind));
        self.inner.dirty.set(true);
        self.inner.layout(true);
    }

    /// Keyboard activation (Return on the list, not on a row button).
    pub fn connect_activate(&self, activate: impl Fn(i64) + 'static) {
        *self.inner.activate.borrow_mut() = Some(Rc::new(activate));
    }

    /// The status page in the empty slot, so a show can say why it is empty.
    pub fn status(&self) -> Option<adw::StatusPage> {
        self.stack
            .child_by_name("empty")
            .and_downcast::<adw::StatusPage>()
    }
}

#[cfg(test)]
mod tests {
    use super::{ROW_HEIGHT, first_visible_index, slot_count_for};

    fn covers(scroll_y: i32, viewport: i32, n: usize, slots: usize) -> bool {
        let first = first_visible_index(scroll_y, viewport, n, slots);
        let top = first as i32 * ROW_HEIGHT;
        let covered = first.saturating_add(slots).min(n);
        let bottom = covered as i32 * ROW_HEIGHT;
        top <= scroll_y && (bottom >= scroll_y + viewport || covered == n)
    }

    #[test]
    fn first_row_starts_at_zero() {
        assert_eq!(first_visible_index(0, 720, 1500, 12), 0);
        assert_eq!(first_visible_index(-20, 720, 1500, 12), 0);
        assert_eq!(first_visible_index(0, 720, 0, 12), 0);
    }

    #[test]
    fn buffer_keeps_one_row_above_the_viewport() {
        // Row 2 begins at 168. The buffer binds row 1 as well.
        assert_eq!(first_visible_index(168, 720, 1500, 12), 1);
        // Still inside row 2: the index does not move.
        assert_eq!(first_visible_index(200, 720, 1500, 12), 1);
        assert_eq!(first_visible_index(167, 720, 1500, 12), 0);
    }

    #[test]
    fn end_of_list_stays_in_range() {
        let slots = 12;
        let n = 20;
        let scroll = content_end(n, 720);
        let first = first_visible_index(scroll, 720, n, slots);
        assert!(first < n);
        assert!(first + slots >= n);
        assert!(covers(scroll, 720, n, slots));
    }

    #[test]
    fn viewport_is_covered_until_the_last_row() {
        let n = 1500;
        let viewport = 720;
        let slots = slot_count_for(viewport);
        let mut y = 0;
        let end = content_end(n, viewport);
        while y < end {
            assert!(
                covers(y, viewport, n, slots),
                "gap at y={y} first={}",
                first_visible_index(y, viewport, n, slots)
            );
            y += 17;
        }
        assert!(covers(end, viewport, n, slots));
    }

    #[test]
    fn short_list_uses_the_whole_model() {
        assert_eq!(first_visible_index(0, 720, 4, 12), 0);
        assert_eq!(first_visible_index(500, 720, 4, 12), 0);
    }

    #[test]
    fn slot_count_tracks_the_viewport() {
        assert_eq!(slot_count_for(0), 12);
        // 720 / 84 + 3 is 11, and the floor is 12 so a short viewport still
        // has a full phone screen of rows.
        assert_eq!(slot_count_for(720), 12);
        assert_eq!(slot_count_for(10_000), 48);
    }

    fn content_end(n: usize, viewport: i32) -> i32 {
        (n as i32 * ROW_HEIGHT - viewport).max(0)
    }
}
