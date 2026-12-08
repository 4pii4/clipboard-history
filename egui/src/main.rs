#![feature(exitcode_exit_method)]
#![allow(clippy::significant_drop_tightening)]

use std::{
    collections::HashSet,
    env,
    error::Error,
    ffi::OsStr,
    hash::BuildHasherDefault,
    io::BufReader,
    mem,
    str,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
        mpsc::{Receiver, Sender},
    },
    thread,
};

use arrayvec::ArrayVec;
use eframe::{
    egui,
    egui::{
        CentralPanel, Event, FontId, Frame, Image, Key, Label, Margin, Modifiers, Panel, Popup,
        PopupCloseBehavior, Pos2, Response, RichText, ScrollArea, Sense, Stroke, TextEdit,
        TextFormat, ThemePreference, Ui, Vec2, ViewportBuilder, ViewportCommand, Widget,
        text::{ByteIndex, LayoutJob, LayoutSection},
    },
};
use image::ImageReader;
use itoa::Integer;
use ringboard_sdk::{
    ClientError,
    core::{Error as CoreError, IoErr, protocol::RingKind},
    search::{CancellationTokenSink, cancellation_token},
    ui_actor::{
        Command, CommandError, DetailedEntry, Message, SearchKind, UiEntry, UiEntryCache,
        controller,
    },
};
use rustc_hash::FxHasher;
use rustix::{
    fs::unlink,
    process::{getpriority_process, setpriority_process},
};

use crate::{
    loader::RingboardLoader,
    startup::{maintain_single_instance, maybe_open_existing_instance_and_exit, sleep_file_name},
};

mod startup;

#[cfg(feature = "trace")]
#[global_allocator]
static GLOBAL: tracy_client::ProfiledAllocator<std::alloc::System> =
    tracy_client::ProfiledAllocator::new(std::alloc::System, 100);

fn main() -> Result<(), eframe::Error> {
    let startup_token = if env::args_os().nth(1).as_deref() == Some(OsStr::new("toggle")) {
        maybe_open_existing_instance_and_exit()
            .inspect_err(|e| {
                eprintln!("Failed to check for existing instance: {e}\nDetails: {e:#?}");
            })
            .ok()
    } else {
        None
    };

    let stop = Arc::new(AtomicBool::new(false));
    let result = eframe::run_native(
        concat!("Ringboard v", env!("CARGO_PKG_VERSION")),
        eframe::NativeOptions {
            viewport: ViewportBuilder::default()
                .with_app_id("ringboard-egui")
                .with_min_inner_size(Vec2::splat(100.))
                .with_inner_size(Vec2::new(666., 777.))
                .with_position(Pos2::ZERO),
            ..Default::default()
        },
        Box::new(|cc| {
            let (command_sender, command_receiver) = mpsc::channel();
            let (response_sender, response_receiver) = mpsc::sync_channel(8);

            thread::spawn({
                let ctx = cc.egui_ctx.clone();
                let command_sender = command_sender.clone();
                let response_sender = response_sender.clone();
                move || {
                    ctx.set_fonts(fonts::compute_fonts());

                    let ringboard_loader = Arc::new(RingboardLoader::new(command_sender));
                    ctx.add_image_loader(ringboard_loader.clone());

                    controller(&command_receiver, |m| {
                        let r = if let Message::LoadedImage { id, image } = m {
                            let ringboard_loader = ringboard_loader.clone();
                            let response_sender = response_sender.clone();
                            thread::spawn(move || {
                                let run = || {
                                    let priority = getpriority_process(None).map_io_err(|| {
                                        "Failed to get image loading thread priority"
                                    })?;
                                    let priority = priority + 1;
                                    setpriority_process(None, priority).map_io_err(|| {
                                        format!(
                                            "Failed to lower image loading thread priority to \
                                             {priority}."
                                        )
                                    })?;
                                    Ok(ImageReader::new(BufReader::new(image))
                                        .with_guessed_format()
                                        .map_io_err(|| {
                                            format!("Failed to guess image format for entry {id}.")
                                        })?
                                        .decode()?)
                                };
                                match run() {
                                    Ok(image) => ringboard_loader.add(id, image),
                                    Err(e) => {
                                        let _ = response_sender.send(Message::Error(e));
                                    }
                                }
                            });
                            Ok(())
                        } else {
                            response_sender.send(m)
                        };
                        if r.is_ok() {
                            ctx.request_repaint();
                        }
                        r
                    });
                }
            });

            let daemon = env::var_os("RINGBOARD_NO_DAEMON").is_none();

            thread::spawn({
                let ctx = cc.egui_ctx.clone();
                let stop = stop.clone();
                move || {
                    ctx.send_viewport_cmd(ViewportCommand::Icon(Some(
                        eframe::icon_data::from_png_bytes(include_bytes!("../logo.jpeg"))
                            .unwrap()
                            .into(),
                    )));

                    // Whether the window is currently shown. On Wayland
                    // hiding means exiting (winit can't hide a surface); on
                    // X11 the daemon hides the window instead. Either way
                    // the user-visible toggle works: shown → hidden,
                    // hidden → shown.
                    let visible = AtomicBool::new(true);
                    let mut open = || {
                        visible.store(true, Ordering::Relaxed);
                        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(ViewportCommand::Focus);
                    };
                    let mut toggle = || {
                        if visible.load(Ordering::Relaxed) {
                            visible.store(false, Ordering::Relaxed);
                            // Wayland: `Visible(false)` is a no-op and there
                            // is no way to unmap a winit surface, so hiding
                            // closes the window. Daemon mode cancels the
                            // close on X11; on Wayland the process exits and
                            // the next toggle starts a fresh instance.
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        } else {
                            visible.store(true, Ordering::Relaxed);
                            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                            ctx.send_viewport_cmd(ViewportCommand::Focus);
                        }
                    };
                    // The single-instance watcher must run on Wayland too:
                    // it is what receives the toggle signal. (`daemon` only
                    // controls whether closing hides the window — an X11
                    // ability — not the watcher.)
                    if let Err(e) =
                        maintain_single_instance(&stop, startup_token, &mut open, &mut toggle)
                    {
                        let _ = response_sender.send(Message::Error(e.into()));
                    }
                }
            });

            if env::var_os("THEME").as_deref().unwrap_or_default() == "light" {
                cc.egui_ctx.set_theme(ThemePreference::Light);
            }

            Ok(Box::new(App::start(
                command_sender,
                response_receiver,
                daemon,
            )))
        }),
    );

    stop.store(true, Ordering::Relaxed);
    {
        let sleep_file = sleep_file_name();
        let _ = unlink(&sleep_file).inspect_err(|e| {
            eprintln!("Failed to delete sleep file: {sleep_file:?}\nError: {e}\nDetails: {e:#?}");
        });
    }

    result
}

struct App {
    requests: Sender<Command>,
    responses: Receiver<Message>,

    state: State,
    daemon: bool,
}

#[derive(Default)]
struct State {
    entries: UiEntries,
    ui: UiState,
}

#[derive(Default)]
struct UiEntries {
    loaded_entries: Box<[UiEntry]>,
    search_results: Box<[UiEntry]>,
    /// True once the main ring has been scrolled to its very end.
    main_page_end: bool,
    /// Set while a `LoadMainPage` request is outstanding, to avoid stacking
    /// duplicate requests while scrolling.
    main_load_in_flight: bool,
    /// Measured content-space top y of each rendered row (index-aligned with
    /// the active entry list). Rebuilt every frame for the rows that were
    /// laid out; unknown rows use the average row height.
    row_offsets: Vec<f32>,
    /// Sum of measured row heights / count — the estimate for unmeasured rows.
    avg_row_height: f32,
    /// Whether `row_offsets` was measured against the search results (true)
    /// or the main list (false). Switching lists invalidates the offsets.
    offsets_for_search: bool,
}

#[derive(Default)]
struct UiState {
    fatal_error: Option<ClientError>,
    last_error: Option<CommandError>,
    highlighted_id: Option<u64>,

    details_requested: Option<u64>,
    detailed_entry: Option<Result<DetailedEntry, CoreError>>,

    query: String,
    search_highlighted_id: Option<u64>,
    search_kind: SearchKind,
    pending_search_token: Option<CancellationTokenSink>,

    was_focused: bool,
    skip_first_focus: bool,

    /// Wall-clock time of the last periodic refresh (see live refresh in
    /// `main_ui`).
    last_refresh_time: f64,

    uri_buf: UriBuf,
}

const URI_PREFIX: &str = "ringboard://";

struct UriBuf {
    buf: [u8; URI_PREFIX.len() + u64::MAX_STR_LEN],
}

impl UriBuf {
    fn format(&mut self, id: u64) -> &str {
        let mut buf = itoa::Buffer::new();
        let str = buf.format(id);

        self.buf[URI_PREFIX.len()..][..str.len()].copy_from_slice(str.as_bytes());
        unsafe { str::from_utf8_unchecked(&self.buf[..URI_PREFIX.len() + str.len()]) }
    }
}

impl Default for UriBuf {
    fn default() -> Self {
        Self {
            buf: *b"ringboard://\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        }
    }
}

impl App {
    fn start(requests: Sender<Command>, responses: Receiver<Message>, daemon: bool) -> Self {
        let mut state = State::default();
        state.ui.skip_first_focus = true;
        Self {
            requests,
            responses,

            state,
            daemon: cfg!(not(feature = "wayland"))
                && {
                    // i3 thinks the closed window is focused if it moves
                    // monitors.
                    option_env!("XDG_CURRENT_DESKTOP")
                        .is_none_or(|de| !de.eq_ignore_ascii_case("i3"))
                }
                && daemon,
        }
    }
}

macro_rules! active_entries {
    ($entries:expr, $state:expr) => {{
        if $state.query.is_empty() {
            &$entries.loaded_entries
        } else {
            &$entries.search_results
        }
    }};
}

macro_rules! active_highlighted_id {
    ($state:ident) => {{
        if $state.query.is_empty() {
            &mut $state.highlighted_id
        } else {
            &mut $state.search_highlighted_id
        }
    }};
}

fn remove_old_images<'a, 'b>(
    ctx: &egui::Context,
    uri_buf: &mut UriBuf,
    old: impl IntoIterator<Item = &'a UiEntry>,
    new: impl IntoIterator<Item = &'b UiEntry>,
) {
    let new_ids: HashSet<_, BuildHasherDefault<FxHasher>> = new
        .into_iter()
        .map(|UiEntry { entry, cache: _ }| entry.rai())
        .collect();

    for dead_id in old
        .into_iter()
        .map(|UiEntry { entry, cache: _ }| entry.rai())
        .filter(|id| !new_ids.contains(id))
    {
        ctx.forget_image(uri_buf.format(dead_id.id()));
    }
}

fn handle_message(message: Message, State { entries, ui }: &mut State, ctx: &egui::Context) {
    let UiEntries {
        loaded_entries,
        search_results,
        main_page_end,
        main_load_in_flight,
        row_offsets,
        avg_row_height,
        offsets_for_search: _,
    } = entries;
    let UiState {
        fatal_error,
        last_error,
        highlighted_id,
        details_requested,
        detailed_entry,
        query: _,
        search_highlighted_id,
        search_kind: _,
        pending_search_token,
        was_focused: _,
        skip_first_focus: _,
        last_refresh_time: _,
        uri_buf,
    } = ui;

    let mut remove_old_images = |entries| {
        remove_old_images(
            ctx,
            uri_buf,
            loaded_entries.iter().chain(&*search_results),
            entries,
        );
    };

    match message {
        Message::FatalDbOpen(e) => *fatal_error = Some(e.into()),
        Message::Error(e) => {
            *last_error = Some(e);
            pending_search_token.take_if(|token| token.is_done());
        }
        Message::LoadedFirstPage {
            entries,
            default_focused_id,
        } => {
            remove_old_images(entries.iter().chain(&*search_results));
            *loaded_entries = entries;
            *main_page_end = false;
            *main_load_in_flight = false;
            // The list was replaced: measured row positions are meaningless.
            *row_offsets = Vec::new();
            *avg_row_height = 0.;
            if highlighted_id.is_none() {
                *highlighted_id = default_focused_id;
            }
        }
        Message::MainPageLoaded {
            entries: new_entries,
            end_of_ring,
        } => {
            *main_load_in_flight = false;
            *main_page_end |= end_of_ring;
            if new_entries.is_empty() {
                return;
            }
            // De-duplicate: entries can shift while we scroll (e.g. new
            // clipboard writes, deletes, or ring wrap-around). Drop anything
            // we already have.
            let existing: HashSet<_, BuildHasherDefault<FxHasher>> = loaded_entries
                .iter()
                .map(|UiEntry { entry, cache: _ }| entry.rai())
                .collect();
            let mut merged =
                Vec::with_capacity(loaded_entries.len() + new_entries.len());
            let mut old: Vec<UiEntry> = mem::take(loaded_entries).into();
            let new = new_entries;
            merged.extend(
                new.into_vec()
                    .into_iter()
                    .filter(|e| !existing.contains(&e.entry.rai())),
            );
            merged.append(&mut old);
            *loaded_entries = merged.into();
        }
        Message::EntryDetails { id, result } => {
            if *details_requested == Some(id) {
                *detailed_entry = Some(result);
            }
        }
        Message::SearchResults(entries) => {
            pending_search_token.take_if(|token| token.is_done());
            remove_old_images(entries.iter().chain(&*loaded_entries));
            *search_highlighted_id = entries.first().map(|e| e.entry.id());
            *search_results = entries;
        }
        Message::FavoriteChange(id) => *active_highlighted_id!(ui) = Some(id),
        Message::Deleted(_) => {}
        Message::LoadedImage { .. } => unreachable!(),
        Message::Pasted => ctx.send_viewport_cmd(ViewportCommand::Close),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        for message in self.responses.try_iter() {
            handle_message(message, &mut self.state, ui);
        }

        let up_pressed =
            ui.input_mut(|i| i.key_pressed(Key::ArrowUp) || i.consume_key(Modifiers::CTRL, Key::K));
        let down_pressed = ui
            .input_mut(|i| i.key_pressed(Key::ArrowDown) || i.consume_key(Modifiers::CTRL, Key::J));

        Panel::top("search_bar")
            .show_separator_line(false)
            .frame(
                Frame::side_top_panel(ui.style())
                    .inner_margin(0.)
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                search_ui(
                    ui,
                    &mut self.state,
                    &self.requests,
                    up_pressed,
                    down_pressed,
                );
            });
        CentralPanel::default()
            .frame(Frame::central_panel(ui.style()).inner_margin(Margin {
                top: 5,
                ..Margin::ZERO
            }))
            .show(ui, |ui| {
                main_ui(
                    ui,
                    &mut self.state,
                    &self.requests,
                    up_pressed,
                    down_pressed,
                );
            });

        if self.daemon && ui.input(|i| i.viewport().close_requested() && !i.modifiers.shift) {
            ui.send_viewport_cmd(ViewportCommand::CancelClose);
            ui.send_viewport_cmd(ViewportCommand::Visible(false));

            self.state = State::default();
            ui.forget_all_images();
        }
    }
}

fn search_ui(
    ui: &mut Ui,
    &mut State {
        entries:
            UiEntries {
                ref loaded_entries,
                ref mut search_results,
                ..
            },
        ui:
            UiState {
                ref mut query,
                ref mut search_kind,
                ref mut search_highlighted_id,
                ref mut pending_search_token,
                ref was_focused,
                ref mut uri_buf,
                ref mut last_error,
                ..
            },
    }: &mut State,
    requests: &Sender<Command>,
    up_pressed: bool,
    down_pressed: bool,
) {
    #[allow(clippy::useless_let_if_seq)]
    let mut search_changed = false;

    if ui.input_mut(|i| i.consume_key(Modifiers::ALT, Key::X)) {
        *search_kind = match search_kind {
            SearchKind::Regex => SearchKind::Plain,
            SearchKind::Plain | SearchKind::Mime => SearchKind::Regex,
        };
        ui.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Text(_))));
        search_changed = true;
    }
    if ui.input_mut(|i| i.consume_key(Modifiers::ALT, Key::M)) {
        *search_kind = match search_kind {
            SearchKind::Mime => SearchKind::Plain,
            SearchKind::Plain | SearchKind::Regex => SearchKind::Mime,
        };
        ui.input_mut(|i| i.events.retain(|e| !matches!(e, Event::Text(_))));
        search_changed = true;
    }

    let response = {
        let search_font = match search_kind {
            SearchKind::Plain => FontId::proportional(17.75),
            SearchKind::Regex | SearchKind::Mime => FontId::monospace(16.),
        };
        let visuals = ui.visuals();
        // Give the search box a distinct, elevated look: rounded card with
        // an accent stroke so it stands out from the entry list.
        let search_frame = Frame::new()
            .fill(visuals.window_fill())
            .corner_radius(visuals.window_corner_radius)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .stroke(Stroke::new(
                1.,
                visuals
                    .widgets
                    .noninteractive
                    .bg_stroke
                    .color
                    .lerp_to_gamma(visuals.strong_text_color(), 0.35),
            ));
        search_frame.show(ui, |ui| {
            ui.add(
                TextEdit::singleline(query)
                    .hint_text(
                        RichText::new(match search_kind {
                            SearchKind::Plain => "Search",
                            SearchKind::Regex => "RegEx search",
                            SearchKind::Mime => "Mime type search",
                        })
                        .weak()
                        .font(search_font.clone()),
                    )
                    .font(search_font)
                    .desired_width(f32::INFINITY)
                    .cursor_at_end(true)
                    .frame(Frame::NONE),
            )
        })
        .inner
    };
    let mut reset = |query: &mut String| {
        remove_old_images(
            ui.ctx(),
            uri_buf,
            loaded_entries.iter().chain(&*search_results),
            loaded_entries,
        );

        *query = String::new();
        *search_results = Box::default();
        *search_highlighted_id = None;
        *last_error = None;
    };

    if ui.input(|input| input.key_pressed(Key::Escape)) && !Popup::is_any_open(ui.ctx()) {
        if query.is_empty() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        reset(query);
    }
    if up_pressed || down_pressed {
        response.surrender_focus();
    }
    if ui.input(|input| input.key_pressed(Key::Slash)) {
        Popup::close_all(ui.ctx());
        response.request_focus();
    }
    if !was_focused && ui.input(|i| i.focused) {
        response.request_focus();
    }

    if !search_changed && !response.changed() {
        return;
    }
    if query.is_empty() {
        reset(query);
        return;
    }

    *last_error = None;
    let (source, sink) = cancellation_token();
    let _ = requests.send(Command::Search {
        query: query.clone().into(),
        kind: *search_kind,
        token: source,
    });
    *pending_search_token = Some(sink);
}

fn show_error(ui: &mut Ui, e: &dyn Error) {
    ui.label(format!("Error: {e}"));
    ui.label(format!("Details: {e:#?}"));
}

fn main_ui(
    ui: &mut Ui,
    state_: &mut State,
    requests: &Sender<Command>,
    up_pressed: bool,
    down_pressed: bool,
) {
    let State { entries, ui: state } = state_;
    let refresh = |state: &mut UiState| {
        state.last_error.take();
        let _ = requests.send(Command::LoadFirstPage);
        if !state.query.is_empty() {
            let (source, sink) = cancellation_token();
            let _ = requests.send(Command::Search {
                query: state.query.clone().into(),
                kind: state.search_kind,
                token: source,
            });
            state.pending_search_token = Some(sink);
        }
    };

    {
        let focused = ui.input(|i| i.focused);
        if !state.was_focused && focused && !state.skip_first_focus {
            refresh(state);
        }
        if focused {
            state.skip_first_focus = false;
        }
        state.was_focused = focused;

        // Live refresh: while the window is open and shown, watch for new
        // clipboard entries so the list is always current (previously the
        // list only refreshed on focus transitions — new clipboard content
        // copied while the window stayed open never appeared).
        if focused && state.query.is_empty() {
            const REFRESH_PERIOD_S: f64 = 1.0;
            let now = ui.input(|i| i.time);
            if now - state.last_refresh_time >= REFRESH_PERIOD_S {
                state.last_refresh_time = now;
                let _ = requests.send(Command::LoadFirstPage);
            }
        }
    }

    if let Some(ref e) = state.fatal_error {
        show_error(ui, e);
        return;
    }
    if let Some(e) = &state.last_error {
        show_error(ui, e);
    }

    let mut try_scroll = false;

    if ui.input_mut(|input| input.consume_key(Modifiers::CTRL, Key::R)) {
        {
            let was_focused = state.was_focused;
            *state_ = State::default();
            state_.ui.was_focused = was_focused;
        }
        Popup::close_all(ui.ctx());
        refresh(&mut state_.ui);
        return;
    }
    let no_popups_open = !Popup::is_any_open(ui.ctx());
    if !active_entries!(entries, state).is_empty() && no_popups_open {
        handle_arrow_keys(
            active_entries!(entries, state),
            active_highlighted_id!(state),
            &mut try_scroll,
            up_pressed,
            down_pressed,
        );
    }
    if ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter))
        && let Some(id) = *active_highlighted_id!(state)
    {
        state.pending_search_token.take();
        let _ = requests.send(Command::Paste(id));
    }

    if active_entries!(entries, state).is_empty() {
        ui.centered_and_justified(|ui| {
            ui.label(
                RichText::new(if state.pending_search_token.is_some() {
                    "Loading…"
                } else {
                    "Nothing to see here"
                })
                .heading(),
            );
        });
    }

    let mut fast_paste_buffer = ArrayVec::<_, 10>::new_const();
    let starting_height = ui.min_rect().min.y;
    let is_searching = !state.query.is_empty();
    let n_entries = active_entries!(entries, state).len();

    // The offsets array is indexed against whichever list is active; when
    // switching between the main list and search results the measurements
    // belong to a different list, so start over.
    if entries.offsets_for_search != is_searching {
        entries.row_offsets.clear();
        entries.offsets_for_search = is_searching;
    }
    // Resize the measured-row bookkeeping to match the entry list.
    if entries.row_offsets.len() != n_entries {
        entries.row_offsets.resize(n_entries, -1.);
    }

    let scroll_output = ScrollArea::vertical().show_viewport(ui, |ui, viewport| {
        let try_popup = ui.input(|input| input.key_pressed(Key::Space))
            && ui.memory(|mem| mem.focused().is_none());
        let usable_height_for_popup = ui.available_size().y - starting_height;

        let visible_entries = active_entries!(entries, state);
        // Snapshot the measurement state so the closures below can read it
        // freely; measurements taken this frame are written back after the
        // rendering scope returns (no aliasing with `visible_entries`).
        let offsets_snapshot: Vec<f32> = entries.row_offsets.clone();
        let avg_row_height = entries.avg_row_height;
        // Fallback height for rows never laid out yet. A sane default keeps
        // the very first frame (nothing measured) from collapsing to zero.
        const DEFAULT_ROW_HEIGHT: f32 = 30.;
        let est_row_height = if avg_row_height > 1. {
            avg_row_height
        } else {
            DEFAULT_ROW_HEIGHT
        };
        let row_offset = move |i: usize| -> f32 {
            let off = offsets_snapshot.get(i).copied().unwrap_or(-1.);
            if off >= 0. {
                off
            } else {
                est_row_height * i as f32
            }
        };

        // --- Virtualized rendering: only lay out rows that can intersect
        // the viewport (plus overscan on both sides), skipping the space of
        // everything else. Keeps the UI fast at any scroll depth.
        const OVERSCAN: f32 = 900.;
        let y_top = (viewport.min.y - OVERSCAN).max(0.);
        let y_bottom = viewport.max.y + OVERSCAN;

        // First row that could intersect y_top (its top is at most one row
        // height above the window start).
        let first_visible = (0..visible_entries.len())
            .find(|&i| row_offset(i) > y_top)
            .unwrap_or(visible_entries.len())
            .saturating_sub(1);
        // First row fully below y_bottom.
        let last_visible = (first_visible..visible_entries.len())
            .find(|&i| row_offset(i) > y_bottom)
            .unwrap_or(visible_entries.len());

        // Declare the full content height so the scrollbar reflects
        // everything (measured + estimated).
        let est_total_height = if visible_entries.is_empty() {
            0.
        } else {
            row_offset(visible_entries.len() - 1) + est_row_height
        };
        ui.set_min_height(est_total_height);

        // Render the visible band inside a child Ui positioned at its
        // content-space y (the `show_rows` trick): the child's cursor
        // starts exactly where the band begins, so row positions are
        // independent of what is culled.
        let band_top = row_offset(first_visible);
        let content_bottom = row_offset(visible_entries.len());
        let band_height = (y_bottom - band_top).max(0.);
        let band_rect = egui::Rect::from_min_size(
            Pos2::new(ui.max_rect().left(), ui.max_rect().top() + band_top),
            egui::Vec2::new(ui.max_rect().width(), band_height),
        );
        // The screen y of content-space 0 — needed to convert measured
        // (screen-space) row positions back to content space.
        let content_origin_y = ui.max_rect().top();
        ui.skip_ahead_auto_ids(first_visible);
        let mut measured_rows: Vec<(usize, f32)> = Vec::new();
        ui.scope_builder(egui::UiBuilder::new().max_rect(band_rect), |ui| {
            let mut prev_was_favorites = false;
            for (i, entry) in visible_entries
                .iter()
                .enumerate()
                .take(last_visible)
                .skip(first_visible)
            {
                let next_was_favorites = entry.entry.ring() == RingKind::Favorites;
                if i > 0 {
                    if prev_was_favorites && !next_was_favorites {
                        ui.add(egui::Separator::default().spacing(12.));
                        ui.painter().line_segment(
                            [
                                Pos2::new(ui.max_rect().left() + 8., ui.min_rect().min.y - 1.),
                                Pos2::new(ui.max_rect().right() - 8., ui.min_rect().min.y - 1.),
                            ],
                            Stroke::new(2., ui.visuals().strong_text_color()),
                        );
                    } else {
                        ui.separator();
                    }
                }
                prev_was_favorites = next_was_favorites;

                let top = ui.next_widget_position().y;
                entry_ui(
                    ui,
                    entry,
                    entries,
                    state,
                    requests,
                    refresh,
                    try_scroll,
                    try_popup,
                    no_popups_open,
                    usable_height_for_popup,
                    i,
                    starting_height,
                    &mut fast_paste_buffer,
                );
                measured_rows.push((i, top - content_origin_y));
            }
        });
        // Apply this frame's measurements (content-space row tops).
        let mut measured_total = 0.;
        let mut previous_top: Option<f32> = None;
        for &(i, top) in &measured_rows {
            if let Some(prev) = previous_top {
                measured_total += top - prev;
            }
            previous_top = Some(top);
            entries.row_offsets[i] = top;
        }
        if measured_rows.len() > 1 {
            entries.avg_row_height = measured_total / (measured_rows.len() - 1) as f32;
        }

        // --- Infinite scroll: approaching the bottom of loaded content
        // with more ring left → ask for the next page.
        content_bottom - viewport.max.y < viewport.height() + OVERSCAN
    });

    // Sending commands inside the scroll closure can re-enter UI state
    // mid-frame; do it out here instead.
    let need_more = scroll_output.inner;
    if need_more && !is_searching && !entries.main_page_end && !entries.main_load_in_flight {
        entries.main_load_in_flight = true;
        let after = entries
            .loaded_entries
            .iter()
            .filter(|e| e.entry.ring() == RingKind::Main)
            .next_back()
            .map(|e| e.entry.rai());
        let _ = requests.send(Command::LoadMainPage { after, count: 100 });
    }

    if let Some(&id) = ui
        .input_mut(|input| {
            (0..10).find(|i| {
                input.consume_key(Modifiers::CTRL, match i {
                    0 => Key::Num0,
                    1 => Key::Num1,
                    2 => Key::Num2,
                    3 => Key::Num3,
                    4 => Key::Num4,
                    5 => Key::Num5,
                    6 => Key::Num6,
                    7 => Key::Num7,
                    8 => Key::Num8,
                    9 => Key::Num9,
                    _ => unreachable!(),
                })
            })
        })
        .and_then(|idx| fast_paste_buffer.get(idx))
    {
        let _ = requests.send(Command::Paste(id));
    }
}

fn entry_ui(
    ui: &mut Ui,
    entry: &UiEntry,
    entries: &UiEntries,
    state: &mut UiState,
    requests: &Sender<Command>,
    refresh: impl FnMut(&mut UiState),
    try_scroll: bool,
    try_popup: bool,
    no_popups_open: bool,
    max_popup_height: f32,
    index: usize,
    top_position: f32,
    fast_paste_buffer: &mut ArrayVec<u64, 10>,
) {
    macro_rules! response {
        ($w:expr) => {
            row_ui(
                ui,
                $w,
                entries,
                state,
                requests,
                refresh,
                entry,
                try_scroll,
                try_popup,
                max_popup_height,
                index,
                top_position,
                fast_paste_buffer,
            )
        };
    }
    let response = match &entry.cache {
        UiEntryCache::Text { one_liner } | UiEntryCache::HighlightedText { one_liner, .. } => {
            let job = LayoutJob {
                text: one_liner.to_string(),
                break_on_newline: false,
                wrap: egui::text::TextWrapping {
                    max_rows: usize::MAX,
                    max_width: f32::INFINITY,
                    break_anywhere: true,
                    ..Default::default()
                },
                sections: {
                    let format = TextFormat {
                        font_id: FontId::monospace(16.),
                        color: ui.visuals().text_color(),
                        ..Default::default()
                    };
                    if let UiEntryCache::HighlightedText {
                        one_liner: _,
                        start,
                        end,
                    } = entry.cache
                    {
                        vec![
                            LayoutSection {
                                leading_space: 0.0,
                                byte_range: ByteIndex(0)..ByteIndex(start),
                                format: format.clone(),
                            },
                            LayoutSection {
                                leading_space: 0.0,
                                byte_range: ByteIndex(start)..ByteIndex(end),
                                format: TextFormat {
                                    underline: Stroke::new(1f32, ui.visuals().strong_text_color()),
                                    ..format.clone()
                                },
                            },
                            LayoutSection {
                                leading_space: 0.0,
                                byte_range: ByteIndex(end)..ByteIndex(one_liner.len()),
                                format,
                            },
                        ]
                    } else {
                        vec![LayoutSection {
                            leading_space: 0.0,
                            byte_range: ByteIndex(0)..ByteIndex(one_liner.len()),
                            format,
                        }]
                    }
                },
                ..LayoutJob::default()
            };
            response!(Label::new(job).wrap_mode(egui::TextWrapMode::Wrap).selectable(false))
        }
        UiEntryCache::Image => response!(
            Image::new(state.uri_buf.format(entry.entry.id()).to_owned())
                .max_height(250.)
                .max_width(ui.available_width() - 10.)
                .fit_to_original_size(1.)
        ),
        UiEntryCache::Binary { mime_type } => response!(
            Label::new(format!("Unable to display format of type {mime_type:?}."))
                .selectable(false)
        ),
        UiEntryCache::Error(e) => {
            show_error(ui, e);
            return;
        }
    };
    if response.clicked() && no_popups_open {
        let _ = requests.send(Command::Paste(entry.entry.id()));
    }
}

fn row_ui(
    ui: &mut Ui,
    widget: impl Widget,
    entries: &UiEntries,
    state: &mut UiState,
    requests: &Sender<Command>,
    mut refresh: impl FnMut(&mut UiState),
    &UiEntry { entry, ref cache }: &UiEntry,
    try_scroll: bool,
    try_popup: bool,
    max_popup_height: f32,
    index: usize,
    top_position: f32,
    fast_paste_buffer: &mut ArrayVec<u64, 10>,
) -> Response {
    let entry_id = entry.id();

    if ui.next_widget_position().y >= top_position
        && ui.input(|i| i.modifiers.ctrl)
        && fast_paste_buffer.try_push(entry_id) == Ok(())
    {
        egui::Area::new(ui.next_auto_id())
            .fixed_pos(ui.next_widget_position())
            .show(ui.ctx(), |ui| {
                ui.code((fast_paste_buffer.len() - 1).to_string());
            });
    }

    let frame_data = Frame::default().inner_margin(5.);
    let mut frame = frame_data.begin(ui);
    frame.content_ui.horizontal(|row| {
        row.add(
            egui::Label::new(
                if entry.ring() == RingKind::Favorites {
                    RichText::new("\u{1F4CC}")
                } else {
                    RichText::new(format!("{index:>3}")).monospace().weak().size(15.)
                },
            )
            .selectable(false),
        );
        row.add_space(6.);
        row.add(widget);
    });

    // Hover pin/unpin toggle on the right edge of each row.
    if ui.ui_contains_pointer()
        && frame
            .content_ui
            .min_rect()
            .contains(ui.input(|i| i.pointer.hover_pos()).unwrap_or_default())
    {
        let mut toggle_pin = |ui: &mut Ui, pin: bool| {
            let label = if pin { "Unpin" } else { "Pin" };
            if ui
                .small_button(RichText::new(label).small())
                .on_hover_text("Pinned items survive history pruning")
                .clicked()
            {
                let _ = requests.send(if pin {
                    Command::Unfavorite(entry_id)
                } else {
                    Command::Favorite(entry_id)
                });
                refresh(state);
            }
        };
        egui::Area::new(ui.next_auto_id())
            .fixed_pos(frame.content_ui.min_rect().right_top() + Vec2::new(-58., 2.))
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .corner_radius(4.)
                    .show(ui, |ui| {
                        ui.set_min_width(50.);
                        toggle_pin(ui, entry.ring() == RingKind::Favorites);
                    });
            });
    }
    frame
        .content_ui
        .set_min_width(frame.content_ui.available_width());
    let response = ui.allocate_rect(
        frame.content_ui.min_rect() + (frame_data.inner_margin + frame_data.outer_margin),
        Sense::click(),
    );
    let highlighted_id = active_highlighted_id!(state);

    if try_scroll {
        if *highlighted_id == Some(entry_id) {
            response.scroll_to_me(None);
        }
    } else if response.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
        *highlighted_id = Some(entry_id);
    }
    if *highlighted_id == Some(entry_id) {
        frame.frame.fill = ui.style().visuals.widgets.hovered.weak_bg_fill;
    }
    frame.paint(ui);

    let popup = Popup::menu(&response).close_behavior(PopupCloseBehavior::CloseOnClickOutside);
    let popup_id = popup.get_id();

    if response.secondary_clicked() || (try_popup && *highlighted_id == Some(entry_id)) {
        Popup::toggle_id(ui.ctx(), popup_id);
    }

    popup.show(|ui| {
        if state.details_requested != Some(entry_id) {
            state.details_requested = Some(entry_id);
            state.detailed_entry = None;
            let _ = requests.send(Command::GetDetails {
                id: entry_id,
                with_text: cache.is_text(),
            });
        }

        ui.set_max_width(frame.content_ui.available_width() - frame.frame.inner_margin.rightf());
        ui.set_max_height(max_popup_height);

        ui.horizontal(|ui| {
            let mut run = |ui: &mut Ui, command| {
                let _ = requests.send(command);
                refresh(state);
                Popup::close_id(ui.ctx(), popup_id);
            };

            match entry.ring() {
                RingKind::Favorites => {
                    if ui.button("Unpin").clicked() {
                        run(ui, Command::Unfavorite(entry_id));
                    }
                }
                RingKind::Main => {
                    if ui.button("Pin").clicked() {
                        run(ui, Command::Favorite(entry_id));
                    }
                }
            }
            if ui.button("Delete").clicked() {
                run(ui, Command::Delete(entry_id));

                let entries = active_entries!(entries, state);
                *active_highlighted_id!(state) = entries
                    .get(index.saturating_add(1))
                    .or_else(|| entries.get(index.saturating_sub(1)))
                    .map(|e| e.entry.id());
            }
        });
        ui.separator();

        ui.label(format!("Id: {entry_id}"));
        match &state.detailed_entry {
            None => {
                ui.separator();
                ui.label("Loading…");
            }
            Some(Ok(DetailedEntry {
                mime_type,
                full_text,
            })) => {
                if !mime_type.is_empty() {
                    ui.label(format!("Mime type: {mime_type}"));
                }
                ui.separator();
                if let Some(full) = full_text {
                    ScrollArea::both()
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.label(RichText::new(&**full).monospace());
                        });
                } else if matches!(cache, UiEntryCache::Image) {
                    ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.add(
                                Image::new(state.uri_buf.format(entry.id()))
                                    .max_width(ui.available_width())
                                    .fit_to_original_size(1.),
                            );
                        });
                } else {
                    ui.label("Binary data.");
                }
            }
            Some(Err(e)) => {
                ui.label(format!("Failed to get entry details:\n{e}Details: {e:#?}"));
            }
        }
    });
    response
}

fn handle_arrow_keys(
    entries: &[UiEntry],
    highlighted_id: &mut Option<u64>,
    try_scroll: &mut bool,
    up_pressed: bool,
    down_pressed: bool,
) {
    if up_pressed {
        *try_scroll = true;
        *highlighted_id = if let &mut Some(id) = highlighted_id {
            let idx = entries.iter().position(|e| e.entry.id() == id);
            if idx == Some(0) || idx.is_none() {
                entries.last().map(|e| e.entry.id())
            } else {
                idx.map(|idx| idx - 1)
                    .and_then(|idx| entries.get(idx))
                    .map(|e| e.entry.id())
            }
        } else {
            entries.last().map(|e| e.entry.id())
        }
    }
    if down_pressed {
        *try_scroll = true;
        *highlighted_id = if let &mut Some(id) = highlighted_id {
            let idx = entries.iter().position(|e| e.entry.id() == id);
            if idx == Some(entries.len() - 1) || idx.is_none() {
                entries.first().map(|e| e.entry.id())
            } else {
                idx.map(|idx| idx + 1)
                    .and_then(|idx| entries.get(idx))
                    .map(|e| e.entry.id())
            }
        } else {
            entries.first().map(|e| e.entry.id())
        }
    }
}

mod loader {
    use std::{
        collections::{HashMap, hash_map::Entry},
        hash::BuildHasherDefault,
        str::FromStr,
        sync::{Arc, Mutex, mpsc::Sender},
    };

    use eframe::{
        egui,
        egui::{
            ColorImage, SizeHint,
            load::{ImageLoadResult, ImageLoader, ImagePoll, LoadError},
        },
    };
    use image::DynamicImage;
    use ringboard_sdk::{core::RingAndIndex, ui_actor::Command};
    use rustc_hash::FxHasher;

    use crate::URI_PREFIX;

    enum CachedImage {
        Queued,
        Computed(Arc<ColorImage>),
    }

    pub struct RingboardLoader {
        requests: Sender<Command>,
        cache: Mutex<HashMap<RingAndIndex, CachedImage, BuildHasherDefault<FxHasher>>>,
    }

    impl RingboardLoader {
        pub const ID: &'static str = egui::generate_loader_id!(RingboardLoader);

        pub fn new(requests: Sender<Command>) -> Self {
            Self {
                requests,
                cache: Mutex::default(),
            }
        }

        pub fn add(&self, id: u64, image: DynamicImage) {
            let key = RingAndIndex::from_id(id).unwrap();
            let value = {
                let size = [image.width() as _, image.height() as _];
                let image_buffer = image.into_rgba8();
                let pixels = image_buffer.into_flat_samples();
                CachedImage::Computed(
                    ColorImage::from_rgba_unmultiplied(size, pixels.as_slice()).into(),
                )
            };

            let Ok(mut cache) = self.cache.lock() else {
                return;
            };
            cache.insert(key, value);
        }
    }

    fn uri_to_id(uri: &str) -> Option<RingAndIndex> {
        uri.strip_prefix(URI_PREFIX)
            .and_then(|id| u64::from_str(id).ok())
            .and_then(|id| RingAndIndex::from_id(id).ok())
    }

    impl ImageLoader for RingboardLoader {
        fn id(&self) -> &str {
            Self::ID
        }

        fn load(&self, _: &egui::Context, uri: &str, _: SizeHint) -> ImageLoadResult {
            let Some(id) = uri_to_id(uri) else {
                return Err(LoadError::NotSupported);
            };

            let Ok(mut cache) = self.cache.lock() else {
                return Err(LoadError::Loading(
                    "Ringboard loader lock poisoned.".to_string(),
                ));
            };
            match cache.entry(id) {
                Entry::Occupied(e) => match e.get() {
                    CachedImage::Queued => Ok(ImagePoll::Pending { size: None }),
                    CachedImage::Computed(image) => Ok(ImagePoll::Ready {
                        image: image.clone(),
                    }),
                },
                Entry::Vacant(v) => {
                    let _ = self.requests.send(Command::LoadImage(id.id()));
                    v.insert(CachedImage::Queued);
                    Ok(ImagePoll::Pending { size: None })
                }
            }
        }

        fn forget(&self, uri: &str) {
            if let Some(id) = uri_to_id(uri)
                && let Ok(mut cache) = self.cache.lock()
            {
                cache.remove(&id);
            }
        }

        fn forget_all(&self) {
            if let Ok(mut cache) = self.cache.lock() {
                *cache = HashMap::default();
            }
        }

        fn byte_size(&self) -> usize {
            let Ok(cache) = self.cache.lock() else {
                return 0;
            };

            cache.capacity() * size_of::<CachedImage>()
                + cache
                    .values()
                    .map(|e| match e {
                        CachedImage::Queued => 0,
                        CachedImage::Computed(image) => {
                            image.pixels.capacity() * size_of::<egui::Color32>()
                        }
                    })
                    .sum::<usize>()
        }
    }
}

mod fonts {
    use eframe::egui::{FontData, FontDefinitions, FontFamily, FontTweak};

    pub fn compute_fonts() -> FontDefinitions {
        let mut fonts = FontDefinitions::default();

        fonts.font_data.insert(
            "AtkinsonHyperlegible".to_owned(),
            FontData::from_static(include_bytes!(
                "../fonts/Atkinson-Hyperlegible-Regular-102.ttf"
            ))
            .tweak(FontTweak {
                y_offset_factor: 0.04,
                ..FontTweak::default()
            })
            .into(),
        );
        fonts.font_data.insert(
            "Cascadia".to_owned(),
            FontData::from_static(include_bytes!("../fonts/CascadiaCode-Light.ttf")).into(),
        );
        fonts.font_data.insert(
            "NotoEmoji".to_owned(),
            FontData::from_static(include_bytes!("../fonts/NotoEmoji-Regular.ttf")).into(),
        );

        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .extend_from_slice(&["Cascadia".into(), "NotoEmoji".into()]);
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .extend_from_slice(&["AtkinsonHyperlegible".to_owned(), "NotoEmoji".to_owned()]);

        #[cfg(feature = "system-fonts")]
        super::system_fonts::add_system_fonts(&mut fonts);

        fonts
    }
}

#[cfg(feature = "system-fonts")]
mod system_fonts {
    use std::{fs, path::PathBuf, sync::Arc};

    use arrayvec::ArrayVec;
    use eframe::egui::{FontData, FontDefinitions, FontFamily};
    use font_kit::{
        family_name::FamilyName, handle::Handle, properties::Properties, source::SystemSource,
    };

    pub fn add_system_fonts(fonts: &mut FontDefinitions) {
        const SYSTEM_FONTS: &[(&str, &[&str])] = &[
            ("japanese", &[
                "Noto Sans JP",
                "Noto Sans CJK JP",
                "Source Han Sans JP",
                "MS Gothic",
            ]),
            ("korean", &["Source Han Sans KR"]),
            ("taiwanese", &["Source Han Sans TW"]),
            ("simplified_chinese", &[
                "Heiti SC",
                "Songti SC",
                "Noto Sans CJK SC",
                "Noto Sans SC",
                "WenQuanYi Zen Hei",
                "SimSun",
                "Noto Sans SC",
                "PingFang SC",
                "Source Han Sans CN",
            ]),
            ("traditional_chinese", &["Source Han Sans HK"]),
            ("arabic_fonts", &[
                "Noto Sans Arabic",
                "Amiri",
                "Lateef",
                "Al Tarikh",
                "Segoe UI",
            ]),
        ];

        let system_source = SystemSource::new();
        let mut already_loaded = ArrayVec::<_, { SYSTEM_FONTS.len() }>::new_const();
        for (region, font_names) in SYSTEM_FONTS {
            let Some(bytes) = load_first_match(&system_source, font_names, &mut already_loaded)
            else {
                continue;
            };

            fonts
                .font_data
                .insert((*region).to_string(), Arc::new(FontData::from_owned(bytes)));

            // Putting proportional fonts into the monospace bucket is a little
            // dumb, but it's better than tofus so eh.
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push((*region).to_string());
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .push((*region).to_string());
        }
    }

    fn load_first_match<const N: usize>(
        system_source: &SystemSource,
        families: &[&str],
        already_loaded: &mut ArrayVec<PathBuf, N>,
    ) -> Option<Vec<u8>> {
        for family in families {
            let Ok(handle) = system_source.select_best_match(
                &[FamilyName::Title((*family).to_string())],
                &Properties::new(),
            ) else {
                continue;
            };

            match handle {
                Handle::Path {
                    path,
                    font_index: _,
                } => {
                    if already_loaded.contains(&path) {
                        return None;
                    }
                    if let Ok(bytes) = fs::read(&path) {
                        already_loaded.push(path);
                        return Some(bytes);
                    }
                }
                Handle::Memory {
                    bytes,
                    font_index: _,
                } => return Some((*bytes).clone()),
            }
        }
        None
    }
}
