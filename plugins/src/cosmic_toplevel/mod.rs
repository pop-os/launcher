mod thumbnail_capture;
mod toplevel_handler;

use cctk::cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::State;
use cctk::sctk::reexports::calloop;
use cctk::wayland_client::Proxy;
use fde::DesktopEntry;
use freedesktop_desktop_entry as fde;
use toplevel_handler::ToplevelUpdate;
use tracing::{debug, error, info, warn};

use crate::cosmic_toplevel::toplevel_handler::ToplevelEntry;
use crate::desktop_entries::utils::{get_description, is_session_cosmic};
use crate::send;
use futures::{
    StreamExt,
    channel::mpsc,
    future::{Either, select},
};
use pop_launcher::{
    IconSource, PluginResponse, PluginSearchResult, Request, async_stdin, async_stdout,
    json_input_stream,
};
use std::borrow::Cow;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use self::toplevel_handler::{ToplevelAction, toplevel_handler};

pub async fn main() {
    let mut tx = async_stdout();

    if !is_session_cosmic() {
        send(&mut tx, PluginResponse::Deactivate).await;
        return;
    }

    let (mut app, mut toplevel_rx) = App::new(tx);

    let mut requests = json_input_stream(async_stdin());
    let mut next_request = requests.next();
    let mut next_event = toplevel_rx.next();
    loop {
        let event = select(next_request, next_event).await;
        match event {
            Either::Left((Some(request), second_to_next_event)) => {
                next_event = second_to_next_event;
                next_request = requests.next();
                match request {
                    Ok(request) => match request {
                        Request::Activate(id) => {
                            debug!("activating {id}");
                            app.activate(id);
                        }
                        Request::Quit(id) => app.quit(id),
                        Request::Refresh(id) => app.refresh(id),
                        Request::Search(query) => {
                            debug!("searching {query}");
                            app.search(&query).await;
                            // clear the ids to ignore, as all just sent are valid
                            app.ids_to_ignore.clear();
                        }
                        Request::Exit => break,
                        _ => (),
                    },
                    Err(why) => {
                        error!("malformed JSON request: {}", why);
                    }
                };
            }
            Either::Right((Some(updates), second_to_next_request)) => {
                next_event = toplevel_rx.next();
                next_request = second_to_next_request;

                for update in updates {
                    match update {
                        ToplevelUpdate::ThumbnailReady {
                            window_id,
                            thumbnail,
                        } => {
                            if let Some(pos) = app.toplevels.iter().position(|t| {
                                t.info.foreign_toplevel.id().protocol_id() == window_id
                            }) {
                                app.toplevels[pos].thumbnail = Some(thumbnail);

                                let entry = app.desktop_entry(&app.toplevels[pos]);
                                let result = app.plugin_search_result(&app.toplevels[pos], &entry);
                                send(&mut app.tx, PluginResponse::Update(result)).await;
                            } else {
                                debug!(
                                    "thumbnail update ignored: window_id={window_id}, no matching toplevel"
                                );
                            }
                        }
                        ToplevelUpdate::Info(mut info) => {
                            if let Some(pos) = app
                                .toplevels
                                .iter()
                                .position(|t| t.info.foreign_toplevel == info.info.foreign_toplevel)
                            {
                                let title_changed =
                                    app.toplevels[pos].info.title != info.info.title;

                                if title_changed {
                                    info.thumbnail = None;

                                    let _ = app.calloop_tx.send(ToplevelAction::RefreshThumbnail(
                                        info.info.foreign_toplevel.clone(),
                                    ));
                                } else if info.thumbnail.is_none() {
                                    info.thumbnail = app.toplevels[pos].thumbnail.clone();
                                }

                                if info.info.state.contains(&State::Activated) {
                                    app.toplevels.remove(pos);
                                    app.toplevels.push(Box::new(info));
                                } else {
                                    *app.toplevels[pos] = info;
                                }
                            } else {
                                app.toplevels.push(Box::new(info));
                            }
                        }
                        ToplevelUpdate::Remove(foreign_toplevel) => {
                            if let Some(pos) = app
                                .toplevels
                                .iter()
                                .position(|t| t.info.foreign_toplevel == foreign_toplevel)
                            {
                                app.toplevels.remove(pos);
                                // ignore requests for this id until after the next search
                                app.ids_to_ignore.push(foreign_toplevel.id().protocol_id());
                            } else {
                                warn!("no toplevel to remove");
                            }
                        }
                    }
                }
            }
            _ => break,
        }
    }
}

struct App<W> {
    locales: Vec<String>,
    desktop_entries: Vec<DesktopEntry>,
    ids_to_ignore: Vec<u32>,
    toplevels: Vec<Box<ToplevelEntry>>,
    calloop_tx: calloop::channel::Sender<ToplevelAction>,
    tx: W,
}

impl<W: AsyncWrite + Unpin> App<W> {
    fn new(tx: W) -> (Self, mpsc::UnboundedReceiver<Vec<ToplevelUpdate>>) {
        let (toplevels_tx, toplevel_rx) = mpsc::unbounded();
        let (calloop_tx, calloop_rx) = calloop::channel::channel();
        let _handle = std::thread::spawn(move || toplevel_handler(toplevels_tx, calloop_rx));

        let locales = fde::get_languages_from_env();

        let desktop_entries = fde::Iter::new(fde::default_paths())
            .map(|path| DesktopEntry::from_path(path, Some(&locales)))
            .filter_map(Result::ok)
            .collect::<Vec<_>>();

        (
            Self {
                locales,
                desktop_entries,
                ids_to_ignore: Vec::new(),
                toplevels: Vec::new(),
                calloop_tx,
                tx,
            },
            toplevel_rx,
        )
    }

    fn activate(&mut self, id: u32) {
        info!("requested to activate: {id}");
        if self.ids_to_ignore.contains(&id) {
            return;
        }
        if let Some(handle) = self.toplevels.iter().find_map(|t| {
            if t.info.foreign_toplevel.id().protocol_id() == id {
                Some(t.info.foreign_toplevel.clone())
            } else {
                None
            }
        }) {
            info!("activating: {id}");
            let _res = self.calloop_tx.send(ToplevelAction::Activate(handle));
        }
    }

    fn quit(&mut self, id: u32) {
        if self.ids_to_ignore.contains(&id) {
            return;
        }
        if let Some(handle) = self.toplevels.iter().find_map(|t| {
            if t.info.foreign_toplevel.id().protocol_id() == id {
                Some(t.info.foreign_toplevel.clone())
            } else {
                None
            }
        }) {
            let _res = self.calloop_tx.send(ToplevelAction::Close(handle));
        }
    }

    fn desktop_entry(&self, info: &ToplevelEntry) -> DesktopEntry {
        let appid = fde::unicase::Ascii::new(info.info.app_id.as_str());

        fde::find_app_by_id(&self.desktop_entries, appid)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| fde::DesktopEntry::from_appid(appid.to_string()).to_owned())
    }

    fn plugin_search_result(
        &self,
        info: &ToplevelEntry,
        entry: &DesktopEntry,
    ) -> PluginSearchResult {
        let icon_name = if let Some(icon) = entry.icon() {
            Cow::Owned(icon.to_owned())
        } else {
            Cow::Borrowed("application-x-executable")
        };

        let id = info.info.foreign_toplevel.id().protocol_id();

        PluginSearchResult {
            // XXX protocol id may be re-used later
            id,
            window: Some((0, id)),
            thumbnail: info.thumbnail.clone(),
            description: info.info.title.clone(),
            name: get_description(entry, &self.locales),
            icon: Some(IconSource::Name(icon_name)),
            keywords: entry
                .keywords(&self.locales)
                .map(|keywords| keywords.into_iter().map(Cow::into_owned).collect()),
            exec: None,
        }
    }

    async fn search(&mut self, query: &str) {
        fn contains_pattern(needle: &str, haystack: &[&str]) -> bool {
            let needle = needle.to_ascii_lowercase();
            haystack.iter().all(|h| needle.contains(h))
        }

        let query = query.to_ascii_lowercase();
        let haystack = query.split_ascii_whitespace().collect::<Vec<&str>>();

        for info in &self.toplevels {
            let entry = self.desktop_entry(info);
            let keywords = entry.keywords(&self.locales);

            let retain = query.is_empty()
                || contains_pattern(&info.info.app_id, &haystack)
                || contains_pattern(&info.info.title, &haystack)
                || keywords.as_ref().is_some_and(|keywords| {
                    keywords.iter().any(|k| contains_pattern(k, &haystack))
                });

            if !retain {
                continue;
            }

            let response = PluginResponse::Append(self.plugin_search_result(info, &entry));

            send(&mut self.tx, response).await;
        }

        send(&mut self.tx, PluginResponse::Finished).await;
        let _ = self.tx.flush().await;
    }

    fn refresh(&mut self, id: u32) {
        if self.ids_to_ignore.contains(&id) {
            return;
        }

        if let Some(handle) = self.toplevels.iter().find_map(|t| {
            if t.info.foreign_toplevel.id().protocol_id() == id {
                Some(t.info.foreign_toplevel.clone())
            } else {
                None
            }
        }) {
            debug!("refreshing thumbnail: {id}");
            let _res = self
                .calloop_tx
                .send(ToplevelAction::RefreshThumbnail(handle));
        }
    }
}
