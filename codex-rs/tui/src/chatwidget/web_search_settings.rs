//! `/websearch`: manage the API key used by the `web_search` tool.
//!
//! Keys live in `<codex_home>/web_search.json` (see `codex_web_tools_extension::credentials`).
//! The tool reads that file on every sampling step, so changes apply without a restart.

use std::path::PathBuf;

use codex_web_tools_extension::credentials;
use codex_web_tools_extension::credentials::KeySource;
use codex_web_tools_extension::credentials::SearchBackend;

use super::*;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;

fn send_info(tx: &AppEventSender, message: String) {
    tx.send(AppEvent::InsertHistoryCell(Box::new(
        history_cell::new_info_event(message, /*hint*/ None),
    )));
}

fn send_error(tx: &AppEventSender, message: String) {
    tx.send(AppEvent::InsertHistoryCell(Box::new(
        history_cell::new_error_event(message),
    )));
}

/// One-line summary of what `web_search` currently uses.
fn status_line(codex_home: &std::path::Path) -> String {
    match credentials::resolve(codex_home) {
        Some(resolved) => match resolved.source {
            KeySource::Environment => format!(
                "web_search uses {} (key from ${})",
                resolved.backend.display_name(),
                resolved.backend.env_var()
            ),
            KeySource::File => format!("web_search uses {}", resolved.backend.display_name()),
        },
        None => {
            "web_search is off: no API key configured (web_fetch works without one)".to_string()
        }
    }
}

impl ChatWidget {
    pub(super) fn open_web_search_settings(&mut self) {
        let codex_home: PathBuf = self.config.codex_home.to_path_buf();
        let stored = credentials::load(&codex_home).unwrap_or_default();
        let active = credentials::resolve(&codex_home).map(|resolved| resolved.backend);

        let mut items = Vec::new();
        for backend in SearchBackend::ALL {
            let has_key = stored.stored_key(backend).is_some();
            let description = match (has_key, active == Some(backend)) {
                (true, true) => "key saved, in use · enter a new key".to_string(),
                (true, false) => "key saved · enter a new key".to_string(),
                (false, _) => format!("enter an API key (get one at {})", backend.key_url()),
            };
            items.push(SelectionItem {
                name: format!("{} API key", backend.display_name()),
                description: Some(description),
                is_current: active == Some(backend),
                actions: vec![Box::new(move |tx: &AppEventSender| {
                    tx.send(AppEvent::OpenWebSearchKeyPrompt(backend));
                })],
                dismiss_on_select: true,
                ..Default::default()
            });
        }
        for backend in SearchBackend::ALL {
            if stored.stored_key(backend).is_some() && active != Some(backend) {
                let codex_home = codex_home.clone();
                items.push(SelectionItem {
                    name: format!("Use {}", backend.display_name()),
                    description: Some("switch to the saved key".to_string()),
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        match credentials::select_backend(&codex_home, backend) {
                            Ok(()) => send_info(tx, status_line(&codex_home)),
                            Err(err) => send_error(
                                tx,
                                format!("Could not update the web search settings: {err}"),
                            ),
                        }
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                });
            }
        }
        for backend in SearchBackend::ALL {
            if stored.stored_key(backend).is_some() {
                let codex_home = codex_home.clone();
                items.push(SelectionItem {
                    name: format!("Remove {} key", backend.display_name()),
                    description: Some("delete the saved key".to_string()),
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        match credentials::remove_api_key(&codex_home, backend) {
                            Ok(_) => send_info(
                                tx,
                                format!(
                                    "Removed the {} key. {}.",
                                    backend.display_name(),
                                    status_line(&codex_home)
                                ),
                            ),
                            Err(err) => send_error(tx, format!("Could not remove the key: {err}")),
                        }
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                });
            }
        }

        self.bottom_pane.show_selection_view(SelectionViewParams {
            title: Some("Web search".to_string()),
            subtitle: Some(status_line(&codex_home)),
            items,
            ..Default::default()
        });
    }

    pub(crate) fn show_web_search_key_prompt(&mut self, backend: SearchBackend) {
        let tx = self.app_event_tx.clone();
        let codex_home: PathBuf = self.config.codex_home.to_path_buf();
        let view = CustomPromptView::new(
            format!("{} API key", backend.display_name()),
            format!(
                "Paste the key and press Enter (create one at {})",
                backend.key_url()
            ),
            /*initial_text*/ String::new(),
            /*context_label*/ None,
            Box::new(move |api_key: String| {
                let api_key = api_key.trim().to_string();
                if api_key.is_empty() {
                    send_error(&tx, "No API key entered.".to_string());
                    return;
                }
                send_info(
                    &tx,
                    format!(
                        "Checking the {} key with a test search…",
                        backend.display_name()
                    ),
                );
                let tx = tx.clone();
                let codex_home = codex_home.clone();
                tokio::spawn(async move {
                    if let Err(err) =
                        codex_web_tools_extension::verify_api_key(backend, &api_key).await
                    {
                        send_error(&tx, format!("The key was not saved: {err}"));
                        return;
                    }
                    match credentials::save_api_key(&codex_home, backend, &api_key) {
                        Ok(()) => {
                            let mut message = format!(
                                "{} key saved; web_search is available from the next turn.",
                                backend.display_name()
                            );
                            if std::env::var_os(backend.env_var()).is_some() {
                                message.push_str(&format!(
                                    " Note: ${} is set and takes precedence.",
                                    backend.env_var()
                                ));
                            }
                            send_info(&tx, message);
                        }
                        Err(err) => send_error(&tx, format!("Could not save the key: {err}")),
                    }
                });
            }),
        )
        .masked();
        self.bottom_pane.show_text_prompt(view);
    }
}
