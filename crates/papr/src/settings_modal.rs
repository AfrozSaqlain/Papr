//! Embedded settings workspace — rendering and keyboard handling.
//!
//! This module owns everything related to the four-tab settings UI:
//!   • Theme   – live-preview theme selector
//!   • General – `startup_page`, `pdf_viewer`, `enabled_plugins`
//!   • Paths   – `library_folders` (multi-entry), `download_path`, `projects_directory`
//!   • Plugins – enable / disable plugins
//!
//! All changes are staged in [`SettingsModalState`] and written to disk
//! when the user explicitly applies them.

use crate::editor::{next_word_boundary, prev_word_boundary};
use crate::state::{
    App, AppMode, Command, GeneralTabFocus, Page, PathEntryState, PathsTabFocus,
    SettingsModalState, SettingsTab, SyncSettingsEditing, SyncTabFocus,
};
use crate::theme::Theme;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use papr_core::Config;
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Modifier, Style},
    symbols::border,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Wrap},
};

// ---------------------------------------------------------------------------
// Public helpers called from main.rs
// ---------------------------------------------------------------------------

/// Startup page display names in the same order as `App::startup_page_options`.
const STARTUP_PAGE_LABELS: &[&str] = &[
    "Dashboard",
    "Discover",
    "Library",
    "Reading Queue",
    "Projects",
];

fn saturating_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Populate the settings workspace state from the current configuration.
pub fn open_settings_modal(app: &mut App, config: &Config, current_theme_name: &str) {
    let modal = &mut app.settings_modal;

    // Remember the original theme so Esc/revert can handle it.
    current_theme_name.clone_into(&mut modal.original_theme);

    // Theme tab
    let theme_lower = current_theme_name.to_lowercase();
    modal.theme_selected = Theme::BUILTIN_THEMES
        .iter()
        .position(|&t| t.to_lowercase() == theme_lower)
        .unwrap_or(0);
    modal.theme_scroll = 0;

    // General tab
    modal.startup_page.clone_from(&config.startup_page);
    let sp_lower = config.startup_page.to_lowercase();
    modal.startup_page_selected = app
        .startup_page_options
        .iter()
        .position(|s| s.to_lowercase() == sp_lower)
        .unwrap_or(0);
    modal.pdf_viewer = config.pdf_viewer.clone().unwrap_or_default();
    modal.pdf_viewer_cursor = modal.pdf_viewer.len();
    modal.general_editing.pdf_viewer = false;
    modal.keyword_entries = config
        .dashboard_keyword_list()
        .into_iter()
        .map(PathEntryState::new)
        .collect();
    modal.keyword_selected = 0;
    modal.general_editing.keyword = false;
    modal.enabled_plugins.clone_from(&config.enabled_plugins);
    modal
        .default_project_compiler
        .clone_from(&config.default_project_compiler);
    modal.transparent_background = config.transparent_background;
    modal.pdf_dark_mode = config.pdf_dark_mode;
    modal.general_focus = GeneralTabFocus::StartupPage;

    // Paths tab
    modal.library_entries = config
        .library_folders
        .iter()
        .map(|p| PathEntryState::new(p.display().to_string()))
        .collect();
    modal.library_selected = 0;
    modal.paths_editing.library = false;
    modal.download_path = config
        .download_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    modal.download_path_cursor = modal.download_path.len();
    modal.paths_editing.download_path = false;
    modal.download_path_error = None;
    modal.projects_directory = config
        .projects_directory
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    modal.projects_directory_cursor = modal.projects_directory.len();
    modal.paths_editing.projects_directory = false;
    modal.projects_directory_error = None;
    modal.paths_focus = PathsTabFocus::LibraryFolders;

    // Plugins tab
    modal.plugins_selected = 0;
    modal.plugins_scroll = 0;

    // Sync tab
    modal.sync_enabled = config.sync.enabled;
    modal.sync_repo.clone_from(&config.sync.github_repo);
    modal.sync_repo_cursor = modal.sync_repo.len();
    modal.sync_token = config.sync.github_token.clone().unwrap_or_default();
    modal.sync_token_cursor = modal.sync_token.len();
    modal.sync_branch.clone_from(&config.sync.branch);
    modal.sync_branch_cursor = modal.sync_branch.len();
    modal.sync_focus = SyncTabFocus::Enabled;
    modal.sync_editing = SyncSettingsEditing::default();

    // Start on Theme tab with Tab Bar Header focused
    modal.tab = SettingsTab::Theme;
    modal.tab_bar_focused = true;

    app.mode = AppMode::Normal;
}

/// Build a [`Config`] from the current staged values in the settings state.
pub fn staged_config(modal: &SettingsModalState, options: &[String], _base: &Config) -> Config {
    let startup_page = options
        .get(modal.startup_page_selected)
        .cloned()
        .unwrap_or_else(|| "dashboard".into());
    let library_folders = modal
        .library_entries
        .iter()
        .filter(|e| !e.text.trim().is_empty())
        .map(|e| PathBuf::from(&e.text))
        .collect();
    let download_path = if modal.download_path.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(&modal.download_path))
    };
    let projects_directory = if modal.projects_directory.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(&modal.projects_directory))
    };
    let pdf_viewer = if modal.pdf_viewer.trim().is_empty() {
        None
    } else {
        Some(modal.pdf_viewer.clone())
    };
    let mut keyword_list = Vec::new();
    for entry in &modal.keyword_entries {
        let trimmed = entry.text.trim();
        if !trimmed.is_empty() {
            keyword_list.push(trimmed.to_string());
        }
    }
    let dashboard_keywords = keyword_list.join(", ");

    let sync = papr_core::config::SyncConfig {
        enabled: modal.sync_enabled,
        github_repo: if modal.sync_repo.trim().is_empty() {
            "papr-library".to_string()
        } else {
            modal.sync_repo.trim().to_string()
        },
        github_token: if modal.sync_token.trim().is_empty() {
            None
        } else {
            Some(modal.sync_token.trim().to_string())
        },
        branch: if modal.sync_branch.trim().is_empty() {
            "main".to_string()
        } else {
            modal.sync_branch.trim().to_string()
        },
    };

    Config {
        theme: Theme::BUILTIN_THEMES
            .get(modal.theme_selected)
            .copied()
            .unwrap_or("catppuccin-mocha")
            .to_owned(),
        transparent_background: modal.transparent_background,
        startup_page,
        pdf_viewer,
        pdf_dark_mode: modal.pdf_dark_mode,
        library_folders,
        download_path,
        projects_directory,
        dashboard_keywords,
        default_project_compiler: modal.default_project_compiler.clone(),
        enabled_plugins: modal.enabled_plugins.clone(),
        sync,
    }
}

// ---------------------------------------------------------------------------
// Keyboard handling
// ---------------------------------------------------------------------------

/// Result of handling a key event inside the settings workspace.
pub enum SettingsKeyResult {
    /// Key was consumed; no further action needed.
    Handled,
    /// Return focus to left navigation sidebar.
    ReturnToSidebar,
    /// User pressed Apply (Enter/Save).
    Apply,
    /// User pressed q — exit application.
    Quit,
    /// Live-preview theme changed — caller must re-load theme.
    PreviewTheme(String),
}

/// Synchronize `theme_selected` to the index of the currently applied theme (`original_theme`).
pub fn sync_theme_selection_to_applied(app: &mut App) {
    let orig = app.settings_modal.original_theme.clone();
    if let Some(pos) = Theme::BUILTIN_THEMES
        .iter()
        .position(|&t| t.eq_ignore_ascii_case(&orig))
    {
        app.settings_modal.theme_selected = pos;
    }
}

/// Paste text into the settings field currently being edited. Returns false
/// when settings focus is not in a text field, allowing normal shortcuts to
/// continue through their existing routing.
pub fn paste_into_active_field(app: &mut App, text: Option<&str>) -> bool {
    if !any_field_editing(app) {
        return false;
    }
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        app.toast = Some("Clipboard does not contain text to paste.".into());
        return true;
    };

    let insert = |value: &mut String, cursor: &mut usize| {
        value.insert_str(*cursor, text);
        *cursor += text.len();
    };
    let modal = &mut app.settings_modal;
    if modal.general_editing.pdf_viewer {
        insert(&mut modal.pdf_viewer, &mut modal.pdf_viewer_cursor);
    } else if modal.general_editing.keyword {
        if let Some(entry) = modal.keyword_entries.get_mut(modal.keyword_selected) {
            insert(&mut entry.text, &mut entry.cursor);
            entry.error = None;
        }
    } else if modal.paths_editing.library {
        if let Some(entry) = modal.library_entries.get_mut(modal.library_selected) {
            insert(&mut entry.text, &mut entry.cursor);
            entry.error = None;
        }
    } else if modal.paths_editing.download_path {
        insert(&mut modal.download_path, &mut modal.download_path_cursor);
        modal.download_path_error = None;
    } else if modal.paths_editing.projects_directory {
        insert(
            &mut modal.projects_directory,
            &mut modal.projects_directory_cursor,
        );
        modal.projects_directory_error = None;
    } else if modal.sync_editing.repo {
        insert(&mut modal.sync_repo, &mut modal.sync_repo_cursor);
    } else if modal.sync_editing.token {
        insert(&mut modal.sync_token, &mut modal.sync_token_cursor);
    } else if modal.sync_editing.branch {
        insert(&mut modal.sync_branch, &mut modal.sync_branch_cursor);
    }
    true
}

/// Handle a key event while focus is inside the settings workspace.
pub fn handle_settings_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let is_editing = any_field_editing(app);
    if let Some(result) = handle_settings_shortcut(app, key, is_editing) {
        return result;
    }

    // Check if current context requires Left/Right for its own control-specific functionality:
    //   • In active text edit mode: Left/Right moves text cursor.
    //   • In General tab when startup_page, default_project_compiler, or transparent_background selector is focused: Left/Right cycles options.
    let consumes_left_right = is_editing
        || (app.settings_modal.tab == SettingsTab::General
            && !app.settings_modal.tab_bar_focused
            && matches!(
                app.settings_modal.general_focus,
                GeneralTabFocus::StartupPage
                    | GeneralTabFocus::DefaultProjectCompiler
                    | GeneralTabFocus::TransparentBackground
                    | GeneralTabFocus::PdfDarkMode
            ));

    // Universal Left / Right Arrow tab cycling across all tabs (where not consumed by control):
    if matches!(key.code, KeyCode::Left | KeyCode::Right) && !consumes_left_right {
        // Theme's left edge returns focus to the navigation panel instead of
        // wrapping back to Plugins, whether the tab bar or its list is focused.
        if key.code == KeyCode::Left && app.settings_modal.tab == SettingsTab::Theme {
            return SettingsKeyResult::ReturnToSidebar;
        }

        let prev_tab = app.settings_modal.tab;
        app.settings_modal.tab = if key.code == KeyCode::Left {
            prev_tab.prev()
        } else {
            prev_tab.next()
        };
        app.settings_modal.tab_bar_focused = true;

        if prev_tab == SettingsTab::Theme && app.settings_modal.tab != SettingsTab::Theme {
            sync_theme_selection_to_applied(app);
            return SettingsKeyResult::PreviewTheme(app.settings_modal.original_theme.clone());
        }
        if app.settings_modal.tab == SettingsTab::Theme {
            sync_theme_selection_to_applied(app);
        }
        return SettingsKeyResult::Handled;
    }

    // Tab Bar Header navigation (when tab_bar_focused is true)
    if app.settings_modal.tab_bar_focused {
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                let prev_tab = app.settings_modal.tab;
                app.settings_modal.tab = prev_tab.prev();
                if app.settings_modal.tab == SettingsTab::Theme {
                    sync_theme_selection_to_applied(app);
                }
                if prev_tab == SettingsTab::Theme && app.settings_modal.tab != SettingsTab::Theme {
                    sync_theme_selection_to_applied(app);
                    return SettingsKeyResult::PreviewTheme(
                        app.settings_modal.original_theme.clone(),
                    );
                }
                return SettingsKeyResult::Handled;
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let prev_tab = app.settings_modal.tab;
                app.settings_modal.tab = prev_tab.next();
                if app.settings_modal.tab == SettingsTab::Theme {
                    sync_theme_selection_to_applied(app);
                }
                if prev_tab == SettingsTab::Theme && app.settings_modal.tab != SettingsTab::Theme {
                    sync_theme_selection_to_applied(app);
                    return SettingsKeyResult::PreviewTheme(
                        app.settings_modal.original_theme.clone(),
                    );
                }
                return SettingsKeyResult::Handled;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => {
                app.settings_modal.tab_bar_focused = false;
                match app.settings_modal.tab {
                    SettingsTab::Theme => {
                        sync_theme_selection_to_applied(app);
                    }
                    SettingsTab::General => {
                        app.settings_modal.general_focus = GeneralTabFocus::StartupPage;
                    }
                    SettingsTab::Paths => {
                        app.settings_modal.paths_focus = PathsTabFocus::LibraryFolders;
                    }
                    SettingsTab::Plugins => {
                        app.settings_modal.plugins_selected = 0;
                    }
                    SettingsTab::Sync => {
                        app.settings_modal.sync_focus = SyncTabFocus::Enabled;
                    }
                }
                return SettingsKeyResult::Handled;
            }
            _ => return SettingsKeyResult::Handled,
        }
    }

    // Tab Body controls (when tab_bar_focused is false)
    match app.settings_modal.tab {
        SettingsTab::Theme => handle_theme_key(app, key),
        SettingsTab::General => handle_general_key(app, key),
        SettingsTab::Paths => handle_paths_key(app, key),
        SettingsTab::Plugins => handle_plugins_key(app, key),
        SettingsTab::Sync => handle_sync_key(app, key),
    }
}

fn handle_settings_shortcut(
    app: &mut App,
    key: KeyEvent,
    is_editing: bool,
) -> Option<SettingsKeyResult> {
    if key.code == KeyCode::Esc {
        if is_editing {
            clear_edit_state(app);
            return Some(SettingsKeyResult::Handled);
        }
        return Some(SettingsKeyResult::ReturnToSidebar);
    }
    if key.code == KeyCode::Char('q') && !is_editing {
        return Some(SettingsKeyResult::Quit);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && key.code == KeyCode::Char('b')
        && !is_editing
    {
        app.dispatch(Command::TogglePalette);
        return Some(SettingsKeyResult::Handled);
    }
    if key.code == KeyCode::Char('?') && !is_editing {
        app.dispatch(Command::ToggleHelp);
        return Some(SettingsKeyResult::Handled);
    }
    if key.code == KeyCode::Char('/') && !is_editing {
        app.page = Page::Discover;
        if let Some(index) = Page::ALL.iter().position(|&page| page == Page::Discover) {
            app.sidebar_index = index;
        }
        app.content_focused = true;
        app.mode = AppMode::Search;
        app.discovery.query_cursor = app.discovery.query.len();
        return Some(SettingsKeyResult::Handled);
    }
    None
}

/// Text input receives the terminal's layout-resolved Unicode character.
fn text_input_char(character: char) -> char {
    character
}

fn any_field_editing(app: &App) -> bool {
    let m = &app.settings_modal;
    m.general_editing.pdf_viewer
        || m.general_editing.keyword
        || m.paths_editing.library
        || m.paths_editing.download_path
        || m.paths_editing.projects_directory
        || m.sync_editing.repo
        || m.sync_editing.token
        || m.sync_editing.branch
}

fn clear_edit_state(app: &mut App) {
    let m = &mut app.settings_modal;
    m.general_editing.pdf_viewer = false;
    m.general_editing.keyword = false;
    m.paths_editing.library = false;
    m.paths_editing.download_path = false;
    m.paths_editing.projects_directory = false;
    m.sync_editing = SyncSettingsEditing::default();
}

// --- Theme tab ---

fn handle_theme_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let count = Theme::BUILTIN_THEMES.len();
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.settings_modal.theme_selected > 0 {
                app.settings_modal.theme_selected -= 1;
                preview_selected_theme(app)
            } else {
                app.settings_modal.tab_bar_focused = true;
                SettingsKeyResult::Handled
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.settings_modal.theme_selected + 1 < count {
                app.settings_modal.theme_selected += 1;
                preview_selected_theme(app)
            } else {
                SettingsKeyResult::Handled
            }
        }
        KeyCode::Left => {
            let prev_tab = app.settings_modal.tab;
            app.settings_modal.tab = prev_tab.prev();
            app.settings_modal.tab_bar_focused = true;
            SettingsKeyResult::PreviewTheme(app.settings_modal.original_theme.clone())
        }
        KeyCode::Right => {
            let prev_tab = app.settings_modal.tab;
            app.settings_modal.tab = prev_tab.next();
            app.settings_modal.tab_bar_focused = true;
            SettingsKeyResult::PreviewTheme(app.settings_modal.original_theme.clone())
        }
        KeyCode::Char(' ') => {
            app.settings_modal.transparent_background = !app.settings_modal.transparent_background;
            SettingsKeyResult::Apply
        }
        KeyCode::Enter => SettingsKeyResult::Apply,
        _ => SettingsKeyResult::Handled,
    }
}

fn preview_selected_theme(app: &App) -> SettingsKeyResult {
    let name = Theme::BUILTIN_THEMES
        .get(app.settings_modal.theme_selected)
        .copied()
        .unwrap_or("catppuccin-mocha");
    SettingsKeyResult::PreviewTheme(name.to_owned())
}

// --- General tab ---

fn handle_general_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let focus = app.settings_modal.general_focus;

    if app.settings_modal.general_editing.pdf_viewer {
        return handle_pdf_viewer_edit(app, key);
    }
    if app.settings_modal.general_editing.keyword {
        return handle_keyword_entry_edit(app, key);
    }

    match focus {
        GeneralTabFocus::StartupPage => handle_startup_page_key(app, key),
        GeneralTabFocus::PdfViewer => handle_pdf_viewer_selector_key(app, key),
        GeneralTabFocus::DashboardKeywords => handle_dashboard_keywords_key(app, key),
        GeneralTabFocus::DefaultProjectCompiler => handle_default_compiler_key(app, key),
        GeneralTabFocus::TransparentBackground => handle_transparent_background_key(app, key),
        GeneralTabFocus::PdfDarkMode => handle_pdf_dark_mode_key(app, key),
        GeneralTabFocus::EnabledPlugins => handle_enabled_plugins_key(app, key),
    }
}

fn handle_startup_page_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.tab_bar_focused = true;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        }
        KeyCode::Left | KeyCode::Char('h') => {
            let opts_len = app.startup_page_options.len();
            if opts_len > 0 {
                app.settings_modal.startup_page_selected =
                    (app.settings_modal.startup_page_selected + opts_len - 1) % opts_len;
                app.settings_modal.startup_page = app
                    .startup_page_options
                    .get(app.settings_modal.startup_page_selected)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        KeyCode::Right | KeyCode::Char('l') => {
            let opts_len = app.startup_page_options.len();
            if opts_len > 0 {
                app.settings_modal.startup_page_selected =
                    (app.settings_modal.startup_page_selected + 1) % opts_len;
                app.settings_modal.startup_page = app
                    .startup_page_options
                    .get(app.settings_modal.startup_page_selected)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        KeyCode::Enter => return SettingsKeyResult::Apply,
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_pdf_viewer_selector_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.general_focus = GeneralTabFocus::StartupPage;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.settings_modal.general_focus = GeneralTabFocus::DashboardKeywords;
            if !app.settings_modal.keyword_entries.is_empty() {
                app.settings_modal.keyword_selected = 0;
            }
        }
        KeyCode::Enter => {
            app.settings_modal.general_editing.pdf_viewer = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_dashboard_keywords_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.settings_modal.keyword_selected > 0 {
                app.settings_modal.keyword_selected -= 1;
            } else {
                app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            let len = app.settings_modal.keyword_entries.len();
            if len > 0 && app.settings_modal.keyword_selected + 1 < len {
                app.settings_modal.keyword_selected += 1;
            } else {
                app.settings_modal.general_focus = GeneralTabFocus::DefaultProjectCompiler;
            }
        }
        KeyCode::Enter => {
            if !app.settings_modal.keyword_entries.is_empty() {
                app.settings_modal.general_editing.keyword = true;
            }
        }
        KeyCode::Char('a') => {
            app.settings_modal
                .keyword_entries
                .push(PathEntryState::new(String::new()));
            app.settings_modal.keyword_selected = app.settings_modal.keyword_entries.len() - 1;
            app.settings_modal.general_editing.keyword = true;
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            let idx = app.settings_modal.keyword_selected;
            if !app.settings_modal.keyword_entries.is_empty() {
                app.settings_modal.keyword_entries.remove(idx);
                if app.settings_modal.keyword_selected >= app.settings_modal.keyword_entries.len()
                    && app.settings_modal.keyword_selected > 0
                {
                    app.settings_modal.keyword_selected -= 1;
                }
                return SettingsKeyResult::Apply;
            }
        }
        KeyCode::Char('K') => {
            let idx = app.settings_modal.keyword_selected;
            if idx > 0 {
                app.settings_modal.keyword_entries.swap(idx, idx - 1);
                app.settings_modal.keyword_selected -= 1;
                return SettingsKeyResult::Apply;
            }
        }
        KeyCode::Char('J') => {
            let idx = app.settings_modal.keyword_selected;
            let len = app.settings_modal.keyword_entries.len();
            if len > 0 && idx + 1 < len {
                app.settings_modal.keyword_entries.swap(idx, idx + 1);
                app.settings_modal.keyword_selected += 1;
                return SettingsKeyResult::Apply;
            }
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_default_compiler_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.general_focus = GeneralTabFocus::DashboardKeywords;
            if !app.settings_modal.keyword_entries.is_empty() {
                app.settings_modal.keyword_selected = app.settings_modal.keyword_entries.len() - 1;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.settings_modal.general_focus = GeneralTabFocus::TransparentBackground;
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') => {
            if app.settings_modal.default_project_compiler == "typst" {
                "latex".clone_into(&mut app.settings_modal.default_project_compiler);
            } else {
                "typst".clone_into(&mut app.settings_modal.default_project_compiler);
            }
        }
        KeyCode::Enter => return SettingsKeyResult::Apply,
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_transparent_background_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.general_focus = GeneralTabFocus::DefaultProjectCompiler;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.settings_modal.general_focus = GeneralTabFocus::PdfDarkMode;
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') => {
            app.settings_modal.transparent_background = !app.settings_modal.transparent_background;
        }
        KeyCode::Char(' ') => {
            app.settings_modal.transparent_background = !app.settings_modal.transparent_background;
            return SettingsKeyResult::Apply;
        }
        KeyCode::Enter => return SettingsKeyResult::Apply,
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_pdf_dark_mode_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.general_focus = GeneralTabFocus::TransparentBackground;
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.settings_modal.general_focus = GeneralTabFocus::EnabledPlugins;
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l') => {
            app.settings_modal.pdf_dark_mode = !app.settings_modal.pdf_dark_mode;
        }
        KeyCode::Char(' ') => {
            app.settings_modal.pdf_dark_mode = !app.settings_modal.pdf_dark_mode;
            return SettingsKeyResult::Apply;
        }
        KeyCode::Enter => return SettingsKeyResult::Apply,
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_enabled_plugins_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.settings_modal.general_focus = GeneralTabFocus::PdfDarkMode;
        }
        KeyCode::Char(' ') => {
            if let Some(plugin) = app.plugins.get(app.settings_modal.plugins_selected) {
                let id = plugin.id.clone();
                if app.settings_modal.enabled_plugins.contains(&id) {
                    app.settings_modal.enabled_plugins.retain(|p| p != &id);
                } else {
                    app.settings_modal.enabled_plugins.push(id);
                }
                return SettingsKeyResult::Apply;
            }
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_pdf_viewer_edit(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Enter => {
            app.settings_modal.general_editing.pdf_viewer = false;
            return SettingsKeyResult::Apply;
        }
        KeyCode::Esc => {
            app.settings_modal.general_editing.pdf_viewer = false;
            return SettingsKeyResult::Handled;
        }
        KeyCode::Char(c) => {
            let c = text_input_char(c);
            let cur = app.settings_modal.pdf_viewer_cursor;
            app.settings_modal.pdf_viewer.insert(cur, c);
            app.settings_modal.pdf_viewer_cursor = cur + c.len_utf8();
        }
        KeyCode::Backspace => {
            let cur = app.settings_modal.pdf_viewer_cursor;
            if cur > 0 {
                let prev = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    prev_word_boundary(&app.settings_modal.pdf_viewer, cur)
                } else {
                    prev_char_boundary(&app.settings_modal.pdf_viewer, cur)
                };
                app.settings_modal.pdf_viewer.drain(prev..cur);
                app.settings_modal.pdf_viewer_cursor = prev;
            }
        }
        KeyCode::Delete => {
            let cur = app.settings_modal.pdf_viewer_cursor;
            if cur < app.settings_modal.pdf_viewer.len() {
                let next = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    next_word_boundary(&app.settings_modal.pdf_viewer, cur)
                } else {
                    next_char_boundary(&app.settings_modal.pdf_viewer, cur)
                };
                app.settings_modal.pdf_viewer.drain(cur..next);
            }
        }
        KeyCode::Left => {
            let cur = app.settings_modal.pdf_viewer_cursor;
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.settings_modal.pdf_viewer_cursor =
                    prev_word_boundary(&app.settings_modal.pdf_viewer, cur);
            } else if cur > 0 {
                app.settings_modal.pdf_viewer_cursor =
                    prev_char_boundary(&app.settings_modal.pdf_viewer, cur);
            }
        }
        KeyCode::Right => {
            let cur = app.settings_modal.pdf_viewer_cursor;
            let len = app.settings_modal.pdf_viewer.len();
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.settings_modal.pdf_viewer_cursor =
                    next_word_boundary(&app.settings_modal.pdf_viewer, cur);
            } else if cur < len {
                app.settings_modal.pdf_viewer_cursor =
                    next_char_boundary(&app.settings_modal.pdf_viewer, cur);
            }
        }
        KeyCode::Home => {
            app.settings_modal.pdf_viewer_cursor = 0;
        }
        KeyCode::End => {
            app.settings_modal.pdf_viewer_cursor = app.settings_modal.pdf_viewer.len();
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

// --- Paths tab ---

fn handle_paths_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let focus = app.settings_modal.paths_focus;

    // Route active text edits
    if app.settings_modal.paths_editing.library && focus == PathsTabFocus::LibraryFolders {
        return handle_library_entry_edit(app, key);
    }
    if app.settings_modal.paths_editing.download_path && focus == PathsTabFocus::DownloadPath {
        return handle_single_path_edit(app, PathsTabFocus::DownloadPath, key);
    }
    if app.settings_modal.paths_editing.projects_directory
        && focus == PathsTabFocus::ProjectsDirectory
    {
        return handle_single_path_edit(app, PathsTabFocus::ProjectsDirectory, key);
    }

    match focus {
        PathsTabFocus::LibraryFolders => handle_library_paths_key(app, key),
        PathsTabFocus::DownloadPath => handle_download_path_key(app, key),
        PathsTabFocus::ProjectsDirectory => handle_projects_path_key(app, key),
    }
}

fn handle_library_paths_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.settings_modal.library_selected > 0 {
                app.settings_modal.library_selected -= 1;
            } else {
                app.settings_modal.tab_bar_focused = true;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            let len = app.settings_modal.library_entries.len();
            if len > 0 && app.settings_modal.library_selected + 1 < len {
                app.settings_modal.library_selected += 1;
            } else {
                app.settings_modal.paths_focus = PathsTabFocus::DownloadPath;
            }
        }
        KeyCode::Enter => {
            if !app.settings_modal.library_entries.is_empty() {
                app.settings_modal.paths_editing.library = true;
            }
        }
        KeyCode::Char('a') => {
            app.settings_modal
                .library_entries
                .push(PathEntryState::new(String::new()));
            app.settings_modal.library_selected = app.settings_modal.library_entries.len() - 1;
            app.settings_modal.paths_editing.library = true;
        }
        KeyCode::Char('d') | KeyCode::Delete => {
            let idx = app.settings_modal.library_selected;
            if !app.settings_modal.library_entries.is_empty() {
                app.settings_modal.library_entries.remove(idx);
                if app.settings_modal.library_selected >= app.settings_modal.library_entries.len()
                    && app.settings_modal.library_selected > 0
                {
                    app.settings_modal.library_selected -= 1;
                }
                return SettingsKeyResult::Apply;
            }
        }
        KeyCode::Char('K') => {
            let idx = app.settings_modal.library_selected;
            if idx > 0 {
                app.settings_modal.library_entries.swap(idx, idx - 1);
                app.settings_modal.library_selected -= 1;
                return SettingsKeyResult::Apply;
            }
        }
        KeyCode::Char('J') => {
            let idx = app.settings_modal.library_selected;
            let len = app.settings_modal.library_entries.len();
            if len > 0 && idx + 1 < len {
                app.settings_modal.library_entries.swap(idx, idx + 1);
                app.settings_modal.library_selected += 1;
                return SettingsKeyResult::Apply;
            }
        }
        KeyCode::Tab => {
            app.settings_modal.paths_focus = PathsTabFocus::DownloadPath;
        }
        KeyCode::BackTab => {
            app.settings_modal.tab_bar_focused = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_download_path_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.paths_focus = PathsTabFocus::LibraryFolders;
            if !app.settings_modal.library_entries.is_empty() {
                app.settings_modal.library_selected = app.settings_modal.library_entries.len() - 1;
            }
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.settings_modal.paths_focus = PathsTabFocus::ProjectsDirectory;
        }
        KeyCode::Enter => {
            app.settings_modal.paths_editing.download_path = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_projects_path_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.paths_focus = PathsTabFocus::DownloadPath;
        }
        KeyCode::Enter => {
            app.settings_modal.paths_editing.projects_directory = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_library_entry_edit(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let idx = app.settings_modal.library_selected;
    match key.code {
        KeyCode::Enter => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let err = validate_path(&entry.text);
                entry.error.clone_from(&err);
                app.settings_modal.paths_editing.library = false;
                if err.is_none() {
                    return SettingsKeyResult::Apply;
                }
            } else {
                app.settings_modal.paths_editing.library = false;
            }
        }
        KeyCode::Esc => {
            app.settings_modal.paths_editing.library = false;
        }
        KeyCode::Char(c) => {
            let c = text_input_char(c);
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let cur = entry.cursor;
                entry.text.insert(cur, c);
                entry.cursor = cur + c.len_utf8();
                entry.error = None;
            }
        }
        KeyCode::Backspace => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let cur = entry.cursor;
                if cur > 0 {
                    let prev = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        prev_word_boundary(&entry.text, cur)
                    } else {
                        prev_char_boundary(&entry.text, cur)
                    };
                    entry.text.drain(prev..cur);
                    entry.cursor = prev;
                    entry.error = None;
                }
            }
        }
        KeyCode::Delete => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let cur = entry.cursor;
                if cur < entry.text.len() {
                    let next = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        next_word_boundary(&entry.text, cur)
                    } else {
                        next_char_boundary(&entry.text, cur)
                    };
                    entry.text.drain(cur..next);
                    entry.error = None;
                }
            }
        }
        KeyCode::Left => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let cur = entry.cursor;
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    entry.cursor = prev_word_boundary(&entry.text, cur);
                } else if cur > 0 {
                    entry.cursor = prev_char_boundary(&entry.text, cur);
                }
            }
        }
        KeyCode::Right => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                let cur = entry.cursor;
                let len = entry.text.len();
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    entry.cursor = next_word_boundary(&entry.text, cur);
                } else if cur < len {
                    entry.cursor = next_char_boundary(&entry.text, cur);
                }
            }
        }
        KeyCode::Home => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                entry.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(entry) = app.settings_modal.library_entries.get_mut(idx) {
                entry.cursor = entry.text.len();
            }
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_single_path_edit(
    app: &mut App,
    focus: PathsTabFocus,
    key: KeyEvent,
) -> SettingsKeyResult {
    if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
        return finish_single_path_edit(app, focus, key.code == KeyCode::Enter);
    }
    match key.code {
        KeyCode::Char(c) => {
            let c = text_input_char(c);
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            let cur = *cursor;
            text.insert(cur, c);
            *cursor = cur + c.len_utf8();
        }
        KeyCode::Backspace => {
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            let cur = *cursor;
            if cur > 0 {
                let prev = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    prev_word_boundary(text, cur)
                } else {
                    prev_char_boundary(text, cur)
                };
                text.drain(prev..cur);
                *cursor = prev;
            }
        }
        KeyCode::Delete => {
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            let cur = *cursor;
            if cur < text.len() {
                let next = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    next_word_boundary(text, cur)
                } else {
                    next_char_boundary(text, cur)
                };
                text.drain(cur..next);
            }
        }
        KeyCode::Left => {
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            let cur = *cursor;
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                *cursor = prev_word_boundary(text, cur);
            } else if cur > 0 {
                *cursor = prev_char_boundary(text, cur);
            }
        }
        KeyCode::Right => {
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            let cur = *cursor;
            let len = text.len();
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                *cursor = next_word_boundary(text, cur);
            } else if cur < len {
                *cursor = next_char_boundary(text, cur);
            }
        }
        KeyCode::Home => {
            let Some((_, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            *cursor = 0;
        }
        KeyCode::End => {
            let Some((text, cursor)) = single_path_text_and_cursor(&mut app.settings_modal, focus)
            else {
                return SettingsKeyResult::Handled;
            };
            *cursor = text.len();
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn finish_single_path_edit(
    app: &mut App,
    focus: PathsTabFocus,
    validate: bool,
) -> SettingsKeyResult {
    if !validate {
        match focus {
            PathsTabFocus::DownloadPath => app.settings_modal.paths_editing.download_path = false,
            PathsTabFocus::ProjectsDirectory => {
                app.settings_modal.paths_editing.projects_directory = false;
            }
            PathsTabFocus::LibraryFolders => {}
        }
        return SettingsKeyResult::Handled;
    }
    match focus {
        PathsTabFocus::DownloadPath => {
            let err = validate_path(&app.settings_modal.download_path);
            app.settings_modal.download_path_error.clone_from(&err);
            app.settings_modal.paths_editing.download_path = false;
            if err.is_none() {
                return SettingsKeyResult::Apply;
            }
        }
        PathsTabFocus::ProjectsDirectory => {
            let err = validate_path(&app.settings_modal.projects_directory);
            app.settings_modal.projects_directory_error.clone_from(&err);
            app.settings_modal.paths_editing.projects_directory = false;
            if err.is_none() {
                return SettingsKeyResult::Apply;
            }
        }
        PathsTabFocus::LibraryFolders => {}
    }
    SettingsKeyResult::Handled
}

fn single_path_text_and_cursor(
    modal: &mut SettingsModalState,
    focus: PathsTabFocus,
) -> Option<(&mut String, &mut usize)> {
    match focus {
        PathsTabFocus::DownloadPath => {
            Some((&mut modal.download_path, &mut modal.download_path_cursor))
        }
        PathsTabFocus::ProjectsDirectory => Some((
            &mut modal.projects_directory,
            &mut modal.projects_directory_cursor,
        )),
        PathsTabFocus::LibraryFolders => None,
    }
}

// --- Plugins tab ---

fn handle_plugins_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let count = app.plugins.len();
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if app.settings_modal.plugins_selected > 0 {
                app.settings_modal.plugins_selected -= 1;
            } else {
                app.settings_modal.tab_bar_focused = true;
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if count > 0 && app.settings_modal.plugins_selected + 1 < count {
                app.settings_modal.plugins_selected += 1;
            }
        }
        KeyCode::Char(' ') => {
            let idx = app.settings_modal.plugins_selected;
            if let Some(plugin) = app.plugins.get(idx) {
                let id = plugin.id.clone();
                if app.settings_modal.enabled_plugins.contains(&id) {
                    app.settings_modal.enabled_plugins.retain(|p| p != &id);
                } else {
                    app.settings_modal.enabled_plugins.push(id);
                }
            }
        }
        KeyCode::Enter => {
            return SettingsKeyResult::Apply;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

// --- Sync tab ---

fn handle_sync_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let focus = app.settings_modal.sync_focus;

    if app.settings_modal.sync_editing.repo {
        return handle_sync_text_edit(app, SyncTabFocus::Repo, key);
    }
    if app.settings_modal.sync_editing.token {
        return handle_sync_text_edit(app, SyncTabFocus::Token, key);
    }
    if app.settings_modal.sync_editing.branch {
        return handle_sync_text_edit(app, SyncTabFocus::Branch, key);
    }

    match focus {
        SyncTabFocus::Enabled => handle_sync_enabled_key(app, key),
        SyncTabFocus::Repo => handle_sync_repo_nav_key(app, key),
        SyncTabFocus::Token => handle_sync_token_nav_key(app, key),
        SyncTabFocus::Branch => handle_sync_branch_nav_key(app, key),
    }
}

fn handle_sync_enabled_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.tab_bar_focused = true;
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.settings_modal.sync_focus = SyncTabFocus::Repo;
        }
        KeyCode::Char(' ') | KeyCode::Enter => {
            app.settings_modal.sync_enabled = !app.settings_modal.sync_enabled;
            return SettingsKeyResult::Apply;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_sync_repo_nav_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.sync_focus = SyncTabFocus::Enabled;
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.settings_modal.sync_focus = SyncTabFocus::Token;
        }
        KeyCode::Enter => {
            app.settings_modal.sync_editing.repo = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_sync_token_nav_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.sync_focus = SyncTabFocus::Repo;
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.settings_modal.sync_focus = SyncTabFocus::Branch;
        }
        KeyCode::Enter => {
            app.settings_modal.sync_editing.token = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_sync_branch_nav_key(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.settings_modal.sync_focus = SyncTabFocus::Token;
        }
        KeyCode::Enter => {
            app.settings_modal.sync_editing.branch = true;
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

fn handle_sync_text_edit(
    app: &mut App,
    focus: SyncTabFocus,
    key: KeyEvent,
) -> SettingsKeyResult {
    if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
        match focus {
            SyncTabFocus::Repo => app.settings_modal.sync_editing.repo = false,
            SyncTabFocus::Token => app.settings_modal.sync_editing.token = false,
            SyncTabFocus::Branch => app.settings_modal.sync_editing.branch = false,
            SyncTabFocus::Enabled => {}
        }
        if key.code == KeyCode::Enter {
            return SettingsKeyResult::Apply;
        }
        return SettingsKeyResult::Handled;
    }

    let (text, cursor) = match focus {
        SyncTabFocus::Repo => (
            &mut app.settings_modal.sync_repo,
            &mut app.settings_modal.sync_repo_cursor,
        ),
        SyncTabFocus::Token => (
            &mut app.settings_modal.sync_token,
            &mut app.settings_modal.sync_token_cursor,
        ),
        SyncTabFocus::Branch => (
            &mut app.settings_modal.sync_branch,
            &mut app.settings_modal.sync_branch_cursor,
        ),
        SyncTabFocus::Enabled => return SettingsKeyResult::Handled,
    };

    match key.code {
        KeyCode::Char(c) => {
            let c = text_input_char(c);
            let cur = *cursor;
            text.insert(cur, c);
            *cursor = cur + c.len_utf8();
        }
        KeyCode::Backspace => {
            let cur = *cursor;
            if cur > 0 {
                let prev = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    prev_word_boundary(text, cur)
                } else {
                    prev_char_boundary(text, cur)
                };
                text.drain(prev..cur);
                *cursor = prev;
            }
        }
        KeyCode::Delete => {
            let cur = *cursor;
            if cur < text.len() {
                let next = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    next_word_boundary(text, cur)
                } else {
                    next_char_boundary(text, cur)
                };
                text.drain(cur..next);
            }
        }
        KeyCode::Left => {
            let cur = *cursor;
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                *cursor = prev_word_boundary(text, cur);
            } else if cur > 0 {
                *cursor = prev_char_boundary(text, cur);
            }
        }
        KeyCode::Right => {
            let cur = *cursor;
            let len = text.len();
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                *cursor = next_word_boundary(text, cur);
            } else if cur < len {
                *cursor = next_char_boundary(text, cur);
            }
        }
        KeyCode::Home => {
            *cursor = 0;
        }
        KeyCode::End => {
            *cursor = text.len();
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Render the embedded settings workspace UI inside `area`.
#[allow(dead_code)]
pub fn render_settings_modal(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    render_settings_ui(frame, area, app, theme);
}

/// Render the embedded settings workspace UI inside `area`.
pub fn render_settings_ui(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let outer_bg = if matches!(theme.background, ratatui::style::Color::Reset) {
        theme.background
    } else {
        theme.surface
    };
    let outer_block = Block::default()
        .title(Line::styled(
            " SETTINGS ",
            if app.content_focused {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
            },
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_set(border::ROUNDED)
        .border_style(if app.content_focused {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.border)
        })
        .style(Style::default().bg(outer_bg));

    let inner = outer_block.inner(area);
    frame.render_widget(outer_block, area);

    let sections = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(2),
    ])
    .split(inner);

    render_tab_bar(frame, sections[0], app, theme);
    render_tab_content(frame, sections[1], app, theme);
    render_footer(frame, sections[2], app, theme);
}

fn render_tab_bar(frame: &mut Frame<'_>, area: Rect, app: &App, theme: &Theme) {
    let is_tab_bar_active = app.content_focused && app.settings_modal.tab_bar_focused;

    let tabs: Vec<Span> = SettingsTab::ALL
        .iter()
        .flat_map(|&tab| {
            let active = tab == app.settings_modal.tab;
            let style = if active {
                if is_tab_bar_active {
                    Style::default()
                        .fg(theme.inverted_fg)
                        .bg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else if app.content_focused {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
                }
            } else {
                Style::default().fg(theme.muted)
            };
            let label = format!(" {} ", tab.title());
            vec![Span::styled(label, style), Span::raw("  ")]
        })
        .collect();

    let tab_line = Paragraph::new(Line::from(tabs));
    frame.render_widget(tab_line, area);

    if area.width > 40 {
        let hint_text = if is_tab_bar_active {
            "◄/► Switch Tab  ▼ Focus Settings"
        } else {
            "◄/► Switch Tab"
        };
        let hint_len = saturating_u16(hint_text.chars().count());
        let hint_area = Rect::new(
            area.x + area.width.saturating_sub(hint_len),
            area.y,
            hint_len,
            1,
        );
        frame.render_widget(
            Paragraph::new(Line::styled(hint_text, Style::default().fg(theme.muted)))
                .alignment(Alignment::Right),
            hint_area,
        );
    }
}

fn render_tab_content(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let divider_area = Rect::new(area.x, area.y, area.width, 1);
    let divider_style = if app.content_focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.border)
    };
    frame.render_widget(
        Paragraph::new(Line::styled("─".repeat(area.width as usize), divider_style)),
        divider_area,
    );
    let content_area = Rect::new(
        area.x,
        area.y + 1,
        area.width,
        area.height.saturating_sub(1),
    );

    match app.settings_modal.tab {
        SettingsTab::Theme => render_theme_tab(frame, content_area, app, theme),
        SettingsTab::General => render_general_tab(frame, content_area, app, theme),
        SettingsTab::Paths => render_paths_tab(frame, content_area, app, theme),
        SettingsTab::Plugins => render_plugins_tab(frame, content_area, app, theme),
        SettingsTab::Sync => render_sync_tab(frame, content_area, app, theme),
    }
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &App, theme: &Theme) {
    let divider_style = if app.content_focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.border)
    };
    let divider = Paragraph::new(Line::styled("─".repeat(area.width as usize), divider_style));
    let div_area = Rect::new(area.x, area.y, area.width, 1);
    frame.render_widget(divider, div_area);

    let footer_area = Rect::new(area.x, area.y + 1, area.width, 1);
    let is_editing = any_field_editing(app);

    let keys = if !app.content_focused {
        vec![
            Span::styled(
                "Right / Enter",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " Focus Settings Workspace",
                Style::default().fg(theme.muted),
            ),
        ]
    } else if is_editing {
        vec![
            Span::styled(
                "Enter",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Commit Edit  ", Style::default().fg(theme.text)),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Cancel Edit", Style::default().fg(theme.text)),
        ]
    } else if app.settings_modal.tab_bar_focused {
        vec![
            Span::styled(
                "◄ / ►",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Switch Tab  ", Style::default().fg(theme.text)),
            Span::styled(
                "▼ / Enter",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Focus Tab Content  ", Style::default().fg(theme.text)),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme.secondary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Return to Navigation", Style::default().fg(theme.muted)),
        ]
    } else {
        vec![
            Span::styled(
                "▲ / ▼",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Navigate Controls  ", Style::default().fg(theme.text)),
            Span::styled(
                "Enter",
                Style::default()
                    .fg(theme.success)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Edit / Apply  ", Style::default().fg(theme.text)),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme.secondary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Return to Navigation", Style::default().fg(theme.muted)),
        ]
    };
    frame.render_widget(Paragraph::new(Line::from(keys)), footer_area);
}

// --- Theme tab rendering ---

fn render_theme_tab(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Length(2), Constraint::Min(4)]).split(area);

    let is_focused = app.content_focused && !app.settings_modal.tab_bar_focused;
    let transparency_status = if app.settings_modal.transparent_background {
        "On"
    } else {
        "Off"
    };

    frame.render_widget(
        Paragraph::new(Line::styled(
            format!(
                "  ↑/↓ to navigate. Space: Transparent Background [{transparency_status}]. Enter to Apply."
            ),
            Style::default().fg(theme.muted),
        )),
        chunks[0],
    );

    let list_area = chunks[1];
    let viewport_h = list_area.height as usize;

    if app.settings_modal.theme_selected < app.settings_modal.theme_scroll {
        app.settings_modal.theme_scroll = app.settings_modal.theme_selected;
    } else if app.settings_modal.theme_selected
        >= app.settings_modal.theme_scroll + viewport_h.max(1)
    {
        app.settings_modal.theme_scroll = app.settings_modal.theme_selected + 1 - viewport_h.max(1);
    }

    let items: Vec<ListItem> = Theme::BUILTIN_THEMES
        .iter()
        .enumerate()
        .map(|(i, &name)| {
            let is_cursor = i == app.settings_modal.theme_selected;
            let is_applied = name.eq_ignore_ascii_case(&app.settings_modal.original_theme);

            let mut style = if is_transparent_theme(theme) {
                if is_cursor && is_focused {
                    Style::default()
                        .fg(theme.accent)
                        .bg(ratatui::style::Color::Reset)
                        .add_modifier(Modifier::BOLD)
                } else if is_cursor {
                    Style::default()
                        .fg(theme.text)
                        .bg(ratatui::style::Color::Reset)
                        .add_modifier(Modifier::BOLD)
                } else if is_focused {
                    Style::default()
                        .fg(focused_settings_muted_color(theme))
                        .bg(ratatui::style::Color::Reset)
                } else {
                    Style::default().fg(theme.muted)
                }
            } else if is_cursor && is_focused {
                Style::default()
                    .fg(theme.text)
                    .bg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else if is_focused {
                Style::default().fg(focused_settings_muted_color(theme))
            } else {
                Style::default().fg(theme.muted)
            };

            if is_applied {
                style = style.add_modifier(Modifier::BOLD);
            }

            let display = name
                .split('-')
                .map(|s| {
                    let mut c = s.chars();
                    match c.next() {
                        None => String::new(),
                        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");

            let prefix = if is_cursor { "> " } else { "  " };
            let suffix = if is_applied { " (Active)" } else { "" };
            let label = format!("{prefix}{display}{suffix}");

            ListItem::new(Line::styled(label, style))
        })
        .collect();

    let mut list_state = ListState::default()
        .with_selected(Some(app.settings_modal.theme_selected))
        .with_offset(app.settings_modal.theme_scroll);

    frame.render_stateful_widget(
        List::new(items).block(focused_block(" Available Themes ", is_focused, theme)),
        list_area,
        &mut list_state,
    );
    app.settings_modal.theme_scroll = list_state.offset();
}

fn handle_keyword_entry_edit(app: &mut App, key: KeyEvent) -> SettingsKeyResult {
    let idx = app.settings_modal.keyword_selected;
    match key.code {
        KeyCode::Enter => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let trimmed = entry.text.trim();
                if trimmed.is_empty() {
                    entry.error = Some("Keyword cannot be empty".to_string());
                    return SettingsKeyResult::Handled;
                }
                entry.text = trimmed.to_string();
                entry.error = None;
                app.settings_modal.general_editing.keyword = false;
                return SettingsKeyResult::Apply;
            }
            app.settings_modal.general_editing.keyword = false;
        }
        KeyCode::Esc => {
            app.settings_modal.general_editing.keyword = false;
        }
        KeyCode::Char(c) => {
            let c = text_input_char(c);
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let cur = entry.cursor;
                entry.text.insert(cur, c);
                entry.cursor = cur + c.len_utf8();
                entry.error = None;
            }
        }
        KeyCode::Backspace => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let cur = entry.cursor;
                if cur > 0 {
                    let prev = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        prev_word_boundary(&entry.text, cur)
                    } else {
                        prev_char_boundary(&entry.text, cur)
                    };
                    entry.text.drain(prev..cur);
                    entry.cursor = prev;
                    entry.error = None;
                }
            }
        }
        KeyCode::Delete => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let cur = entry.cursor;
                if cur < entry.text.len() {
                    let next = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        next_word_boundary(&entry.text, cur)
                    } else {
                        next_char_boundary(&entry.text, cur)
                    };
                    entry.text.drain(cur..next);
                    entry.error = None;
                }
            }
        }
        KeyCode::Left => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let cur = entry.cursor;
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    entry.cursor = prev_word_boundary(&entry.text, cur);
                } else if cur > 0 {
                    entry.cursor = prev_char_boundary(&entry.text, cur);
                }
            }
        }
        KeyCode::Right => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                let cur = entry.cursor;
                let len = entry.text.len();
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    entry.cursor = next_word_boundary(&entry.text, cur);
                } else if cur < len {
                    entry.cursor = next_char_boundary(&entry.text, cur);
                }
            }
        }
        KeyCode::Home => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                entry.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(entry) = app.settings_modal.keyword_entries.get_mut(idx) {
                entry.cursor = entry.text.len();
            }
        }
        _ => {}
    }
    SettingsKeyResult::Handled
}

// --- General tab rendering ---

fn render_general_tab(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let kw_count = app.settings_modal.keyword_entries.len();
    let stacked_toggles = area.height >= 23;
    let reserved_rows = if stacked_toggles { 16 } else { 13 };
    let kw_height = saturating_u16(kw_count)
        .saturating_add(2)
        .max(4)
        .min(area.height.saturating_sub(reserved_rows));

    let is_body_active = app.content_focused && !app.settings_modal.tab_bar_focused;
    let startup_focused =
        is_body_active && app.settings_modal.general_focus == GeneralTabFocus::StartupPage;
    let viewer_focused =
        is_body_active && app.settings_modal.general_focus == GeneralTabFocus::PdfViewer;
    let keywords_focused =
        is_body_active && app.settings_modal.general_focus == GeneralTabFocus::DashboardKeywords;
    let compiler_focused = is_body_active
        && app.settings_modal.general_focus == GeneralTabFocus::DefaultProjectCompiler;
    let transparent_focused = is_body_active
        && app.settings_modal.general_focus == GeneralTabFocus::TransparentBackground;
    let pdf_dark_focused =
        is_body_active && app.settings_modal.general_focus == GeneralTabFocus::PdfDarkMode;

    let plugins_area = if stacked_toggles {
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(kw_height),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(3),
        ])
        .margin(1)
        .split(area);

        render_startup_page_setting(frame, chunks[0], app, startup_focused, theme);
        render_pdf_viewer_setting(frame, chunks[1], app, viewer_focused, theme);
        render_dashboard_keywords(frame, chunks[2], app, keywords_focused, theme);
        render_default_compiler_setting(frame, chunks[3], app, compiler_focused, theme);
        render_transparent_background_setting(frame, chunks[4], app, transparent_focused, theme);
        render_pdf_dark_mode_setting(frame, chunks[5], app, pdf_dark_focused, false, theme);
        chunks[6]
    } else {
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(kw_height),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(3),
        ])
        .margin(1)
        .split(area);
        let toggle_cols =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(chunks[4]);

        render_startup_page_setting(frame, chunks[0], app, startup_focused, theme);
        render_pdf_viewer_setting(frame, chunks[1], app, viewer_focused, theme);
        render_dashboard_keywords(frame, chunks[2], app, keywords_focused, theme);
        render_default_compiler_setting(frame, chunks[3], app, compiler_focused, theme);
        render_transparent_background_setting(
            frame,
            toggle_cols[0],
            app,
            transparent_focused,
            theme,
        );
        render_pdf_dark_mode_setting(frame, toggle_cols[1], app, pdf_dark_focused, true, theme);
        chunks[5]
    };

    // enabled_plugins
    let plugins_focused =
        is_body_active && app.settings_modal.general_focus == GeneralTabFocus::EnabledPlugins;
    let enabled_count = app.settings_modal.enabled_plugins.len();
    let plugin_hint = if app.plugins.is_empty() {
        "No plugins installed.".to_owned()
    } else {
        format!(
            "{}/{} plugins enabled — go to Plugins tab to manage",
            enabled_count,
            app.plugins.len()
        )
    };
    frame.render_widget(
        Paragraph::new(Line::styled(
            plugin_hint,
            setting_value_style(plugins_focused, theme),
        ))
        .block(focused_block(
            " Plugins (see Plugins tab) ",
            plugins_focused,
            theme,
        )),
        plugins_area,
    );
}

fn render_default_compiler_setting(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    focused: bool,
    theme: &Theme,
) {
    let compiler_label = match app.settings_modal.default_project_compiler.as_str() {
        "typst" => "Typst",
        _ => "LaTeX",
    };
    let compiler_text = format!(" ◄  {compiler_label}  ► ");
    frame.render_widget(
        Paragraph::new(Line::styled(
            compiler_text,
            setting_value_style(focused, theme),
        ))
        .block(focused_block(
            " Default Project Compiler (◄/► to cycle) ",
            focused,
            theme,
        )),
        area,
    );
}

fn render_transparent_background_setting(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    focused: bool,
    theme: &Theme,
) {
    let transparent_label = if app.settings_modal.transparent_background {
        "Enabled"
    } else {
        "Disabled"
    };
    let transparent_text = format!(" ◄  {transparent_label}  ► ");
    let title = if area.width < 52 {
        " Transparent BG (◄/► or Space) "
    } else {
        " Transparent Background (◄/► or Space to toggle) "
    };
    frame.render_widget(
        Paragraph::new(Line::styled(
            transparent_text,
            setting_value_style(focused, theme),
        ))
        .block(focused_block(title, focused, theme)),
        area,
    );
}

fn render_pdf_dark_mode_setting(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    focused: bool,
    compact: bool,
    theme: &Theme,
) {
    let dark_label = if app.settings_modal.pdf_dark_mode {
        "Enabled"
    } else {
        "Disabled"
    };
    let dark_text = format!(" ◄  {dark_label}  ► ");
    let title = if compact || area.width < 52 {
        " PDF Dark Mode (◄/► or Space) "
    } else {
        " Internal PDF Dark Mode (◄/► or Space to toggle) "
    };
    frame.render_widget(
        Paragraph::new(Line::styled(dark_text, setting_value_style(focused, theme)))
            .block(focused_block(title, focused, theme)),
        area,
    );
}

fn render_startup_page_setting(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    focused: bool,
    theme: &Theme,
) {
    let current_label = STARTUP_PAGE_LABELS
        .get(app.settings_modal.startup_page_selected)
        .copied()
        .unwrap_or("Dashboard");
    let startup_text = format!(
        " ◄  {}  ►   ({}/{}) ",
        current_label,
        app.settings_modal.startup_page_selected + 1,
        STARTUP_PAGE_LABELS.len()
    );
    let style = Style::default()
        .fg(if focused { theme.text } else { theme.muted })
        .add_modifier(if focused {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    frame.render_widget(
        Paragraph::new(Line::styled(startup_text, style)).block(focused_block(
            " Startup Page (◄/► to cycle) ",
            focused,
            theme,
        )),
        area,
    );
}

fn render_pdf_viewer_setting(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    focused: bool,
    theme: &Theme,
) {
    let editing = app.settings_modal.general_editing.pdf_viewer;
    let title = if editing {
        " PDF Viewer Command [editing — Enter commit, Esc cancel] "
    } else {
        " PDF Viewer Command (Enter to edit) "
    };
    let style = if editing {
        Style::default().fg(theme.text)
    } else {
        setting_value_style(focused, theme)
    };
    frame.render_widget(
        Paragraph::new(Line::styled(&app.settings_modal.pdf_viewer, style))
            .block(focused_block(title, focused, theme)),
        area,
    );
    if editing {
        let visible_cols = saturating_u16(
            app.settings_modal.pdf_viewer[..app.settings_modal.pdf_viewer_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((area.x + 1 + visible_cols, area.y + 1));
    }
}

fn render_dashboard_keywords(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    focused: bool,
    theme: &Theme,
) {
    let editing = app.settings_modal.general_editing.keyword;
    let title = if editing {
        " Dashboard Search Keywords [editing — Enter commit, Esc cancel] "
    } else {
        " Dashboard Search Keywords  a Add  d Remove  K/J Reorder  Enter Edit "
    };
    let block = focused_block(title, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let sel = app.settings_modal.keyword_selected;
    let entries = &app.settings_modal.keyword_entries;

    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(
                "  No keywords configured. Press a to add one.",
                Style::default().fg(theme.muted),
            )),
            inner,
        );
        return;
    }

    let wrap_width = inner.width.saturating_sub(2).max(1) as usize;
    let mut y_offset = 0u16;

    for (i, entry) in entries.iter().enumerate() {
        if y_offset >= inner.height {
            break;
        }
        let is_selected = i == sel && focused;
        let is_editing = editing && is_selected;

        let text_rows = saturating_u16(entry.text.len().div_ceil(wrap_width.max(1)).max(1));
        let error_rows = u16::from(entry.error.is_some());
        let total_rows = text_rows + error_rows;

        let row_area = Rect::new(
            inner.x,
            inner.y + y_offset,
            inner.width,
            total_rows.min(inner.height - y_offset),
        );

        let base_style = if is_transparent_theme(theme) {
            if is_selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else if focused {
                Style::default().fg(focused_settings_muted_color(theme))
            } else {
                Style::default().fg(theme.muted)
            }
        } else if is_selected {
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
        } else if focused {
            Style::default().fg(focused_settings_muted_color(theme))
        } else {
            Style::default().fg(theme.muted)
        };
        let prefix = if is_selected { "> " } else { "  " };

        let display_text = format!("{}{}", prefix, entry.text);
        let paragraph = Paragraph::new(display_text)
            .style(base_style)
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, row_area);

        if let Some(ref err) = entry.error {
            let err_area = Rect::new(
                row_area.x + 2,
                row_area.y + text_rows,
                row_area.width.saturating_sub(2),
                1,
            );
            frame.render_widget(
                Paragraph::new(format!("⚠ {err}")).style(Style::default().fg(theme.warning)),
                err_area,
            );
        }

        if is_editing {
            let cur = saturating_u16(entry.text[..entry.cursor].chars().count());
            let wrap_width = saturating_u16(wrap_width);
            let cursor_x = row_area.x + 2 + (cur % wrap_width);
            let cursor_y = row_area.y + (cur / wrap_width);
            if cursor_y < inner.y + inner.height {
                frame.set_cursor_position((cursor_x, cursor_y));
            }
        }

        y_offset += total_rows;
    }
}

// --- Paths tab rendering ---

fn render_paths_tab(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let chunks = Layout::vertical([
        Constraint::Percentage(50),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Min(0),
    ])
    .margin(1)
    .split(area);

    let is_body_active = app.content_focused && !app.settings_modal.tab_bar_focused;

    let library_focused =
        is_body_active && app.settings_modal.paths_focus == PathsTabFocus::LibraryFolders;
    let download_focused =
        is_body_active && app.settings_modal.paths_focus == PathsTabFocus::DownloadPath;
    let projects_focused =
        is_body_active && app.settings_modal.paths_focus == PathsTabFocus::ProjectsDirectory;

    render_library_folders(frame, chunks[0], app, library_focused, theme);

    render_single_path_field(
        frame,
        chunks[1],
        " Download Path (Enter to edit) ",
        &app.settings_modal.download_path,
        app.settings_modal.download_path_cursor,
        app.settings_modal.paths_editing.download_path,
        download_focused,
        app.settings_modal.download_path_error.as_deref(),
        theme,
    );

    render_single_path_field(
        frame,
        chunks[2],
        " Projects Directory (Enter to edit) ",
        &app.settings_modal.projects_directory,
        app.settings_modal.projects_directory_cursor,
        app.settings_modal.paths_editing.projects_directory,
        projects_focused,
        app.settings_modal.projects_directory_error.as_deref(),
        theme,
    );

    if app.settings_modal.paths_editing.download_path && download_focused {
        let cur = saturating_u16(
            app.settings_modal.download_path[..app.settings_modal.download_path_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((chunks[1].x + 1 + cur, chunks[1].y + 1));
    } else if app.settings_modal.paths_editing.projects_directory && projects_focused {
        let cur = saturating_u16(
            app.settings_modal.projects_directory[..app.settings_modal.projects_directory_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((chunks[2].x + 1 + cur, chunks[2].y + 1));
    }
}

fn render_library_folders(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    focused: bool,
    theme: &Theme,
) {
    let editing = app.settings_modal.paths_editing.library;
    let title = if editing {
        " Library Folders [editing — Enter commit, Esc cancel] "
    } else {
        " Library Folders  a Add  d Remove  K/J Reorder  Enter Edit "
    };
    let block = focused_block(title, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let sel = app.settings_modal.library_selected;
    let entries = &app.settings_modal.library_entries;

    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(
                "  No library folders. Press a to add one.",
                Style::default().fg(theme.muted),
            )),
            inner,
        );
        return;
    }

    let wrap_width = inner.width.saturating_sub(2).max(1) as usize;
    let mut y_offset = 0u16;

    for (i, entry) in entries.iter().enumerate() {
        if y_offset >= inner.height {
            break;
        }
        let is_selected = i == sel && focused;
        let is_editing = editing && is_selected;

        let text_rows = saturating_u16(entry.text.len().div_ceil(wrap_width.max(1)).max(1));
        let error_rows = u16::from(entry.error.is_some());
        let total_rows = text_rows + error_rows;

        let row_area = Rect::new(
            inner.x,
            inner.y + y_offset,
            inner.width,
            total_rows.min(inner.height - y_offset),
        );

        let base_style = if is_transparent_theme(theme) {
            if is_selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else if focused {
                Style::default().fg(focused_settings_muted_color(theme))
            } else {
                Style::default().fg(theme.muted)
            }
        } else if is_selected {
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
        } else if focused {
            Style::default().fg(focused_settings_muted_color(theme))
        } else {
            Style::default().fg(theme.muted)
        };
        let prefix = if is_selected { "> " } else { "  " };
        let display_text = format!("{}{}", prefix, entry.text);

        if is_editing {
            frame.render_widget(
                Paragraph::new(Line::styled(
                    &display_text,
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                ))
                .wrap(Wrap { trim: false }),
                row_area,
            );
            let before_cursor = format!("{}{}", prefix, &entry.text[..entry.cursor]);
            let col = saturating_u16(before_cursor.chars().count());
            let cursor_row = col / inner.width.max(1);
            let cursor_col = col % inner.width.max(1);
            if inner.y + y_offset + cursor_row < inner.y + inner.height {
                frame.set_cursor_position((inner.x + cursor_col, inner.y + y_offset + cursor_row));
            }
        } else {
            frame.render_widget(
                Paragraph::new(Line::styled(&display_text, base_style)).wrap(Wrap { trim: false }),
                row_area,
            );
        }

        if let Some(ref err) = entry.error {
            let err_y = y_offset + text_rows;
            if err_y < inner.height {
                let err_area = Rect::new(inner.x, inner.y + err_y, inner.width, 1);
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!("  ⚠ {err}"),
                        Style::default().fg(theme.error),
                    )),
                    err_area,
                );
            }
        }

        y_offset += total_rows;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_single_path_field(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    text: &str,
    _cursor: usize,
    editing: bool,
    focused: bool,
    error: Option<&str>,
    theme: &Theme,
) {
    let effective_title = if error.is_some() {
        format!("{} ⚠", title.trim_end())
    } else {
        title.to_owned()
    };
    let block = focused_block(&effective_title, focused, theme);
    let style = if editing {
        Style::default().fg(theme.text)
    } else if error.is_some() {
        Style::default().fg(theme.error)
    } else {
        setting_value_style(focused, theme)
    };
    let content = if let Some(err) = error {
        format!("{text} — {err}")
    } else {
        text.to_owned()
    };
    frame.render_widget(
        Paragraph::new(Line::styled(content, style)).block(block),
        area,
    );
}

// --- Plugins tab rendering ---

fn render_plugins_tab(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let is_focused = app.content_focused && !app.settings_modal.tab_bar_focused;

    if app.plugins.is_empty() {
        let block = focused_block(" Plugins ", is_focused, theme);
        frame.render_widget(
            Paragraph::new(Line::styled(
                "  No plugins installed.",
                Style::default().fg(theme.muted),
            ))
            .block(block),
            area,
        );
        return;
    }

    let enabled_ids = &app.settings_modal.enabled_plugins;
    let items: Vec<ListItem> = app
        .plugins
        .iter()
        .enumerate()
        .map(|(i, plugin)| {
            let selected = i == app.settings_modal.plugins_selected && is_focused;
            let staged_enabled = enabled_ids.contains(&plugin.id);
            let check = if staged_enabled { "✓" } else { "✗" };
            let focused_muted = focused_settings_muted_color(theme);
            let (check_style, name_style, detail_style) = if selected {
                (
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(theme.text),
                )
            } else if is_focused {
                (
                    Style::default().fg(theme.text),
                    Style::default().fg(theme.text),
                    Style::default().fg(focused_muted),
                )
            } else {
                let muted = Style::default().fg(theme.muted);
                (muted, muted, muted)
            };
            let prefix = if selected { "> " } else { "  " };
            ListItem::new(Line::from(vec![
                Span::styled(prefix, name_style),
                Span::styled(format!("[{check}] "), check_style),
                Span::styled(format!("{} ", plugin.name), name_style),
                Span::styled(format!("v{}", plugin.version), detail_style),
                Span::raw("  "),
                Span::styled(&plugin.description, detail_style),
            ]))
        })
        .collect();

    let viewport_h = area.height.saturating_sub(2) as usize;
    if app.settings_modal.plugins_selected < app.settings_modal.plugins_scroll {
        app.settings_modal.plugins_scroll = app.settings_modal.plugins_selected;
    } else if app.settings_modal.plugins_selected
        >= app.settings_modal.plugins_scroll + viewport_h.max(1)
    {
        app.settings_modal.plugins_scroll =
            app.settings_modal.plugins_selected + 1 - viewport_h.max(1);
    }

    let mut state = ListState::default()
        .with_selected(Some(app.settings_modal.plugins_selected))
        .with_offset(app.settings_modal.plugins_scroll);

    frame.render_stateful_widget(
        List::new(items)
            .block(focused_block(
                " Plugins — Space to toggle  Enter to Apply ",
                is_focused,
                theme,
            ))
            .highlight_style(if is_transparent_theme(theme) {
                Style::default().bg(ratatui::style::Color::Reset)
            } else {
                Style::default().bg(theme.surface)
            }),
        area,
        &mut state,
    );
    app.settings_modal.plugins_scroll = state.offset();
}

// --- Sync tab rendering ---

fn render_sync_tab(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Min(0),
    ])
    .margin(1)
    .split(area);

    let is_body_active = app.content_focused && !app.settings_modal.tab_bar_focused;

    let enabled_focused = is_body_active && app.settings_modal.sync_focus == SyncTabFocus::Enabled;
    let repo_focused = is_body_active && app.settings_modal.sync_focus == SyncTabFocus::Repo;
    let token_focused = is_body_active && app.settings_modal.sync_focus == SyncTabFocus::Token;
    let branch_focused = is_body_active && app.settings_modal.sync_focus == SyncTabFocus::Branch;

    // Info banner
    let banner_text = "Sync paper IDs across devices via your private GitHub repo (auto-created if missing).";
    frame.render_widget(
        Paragraph::new(Line::styled(banner_text, Style::default().fg(theme.muted)))
            .block(focused_block(" GitHub Synchronization ", false, theme)),
        chunks[0],
    );

    // Enabled toggle
    let enabled_label = if app.settings_modal.sync_enabled {
        "[✔] Enabled  (Space / Enter to toggle)"
    } else {
        "[ ] Disabled (Space / Enter to toggle)"
    };
    let enabled_style = if enabled_focused {
        Style::default().fg(theme.accent).add_modifier(Modifier::BOLD)
    } else if app.settings_modal.sync_enabled {
        Style::default().fg(theme.success)
    } else {
        Style::default().fg(theme.muted)
    };
    frame.render_widget(
        Paragraph::new(Line::styled(enabled_label, enabled_style))
            .block(focused_block(" Sync Status ", enabled_focused, theme)),
        chunks[1],
    );

    // Repository input
    render_single_path_field(
        frame,
        chunks[2],
        " Repository Name (Enter to edit) ",
        &app.settings_modal.sync_repo,
        app.settings_modal.sync_repo_cursor,
        app.settings_modal.sync_editing.repo,
        repo_focused,
        None,
        theme,
    );

    // Token input
    let token_display = if app.settings_modal.sync_token.is_empty() {
        "None (or set PAPR_GITHUB_TOKEN environment variable)".to_string()
    } else if app.settings_modal.sync_editing.token {
        app.settings_modal.sync_token.clone()
    } else {
        let len = app.settings_modal.sync_token.len();
        format!("ghp_•••••••••••••••• ({len} chars)")
    };
    render_single_path_field(
        frame,
        chunks[3],
        " GitHub Personal Access Token (Enter to edit or Ctrl+V to paste) ",
        &token_display,
        app.settings_modal.sync_token_cursor,
        app.settings_modal.sync_editing.token,
        token_focused,
        None,
        theme,
    );

    // Branch input
    render_single_path_field(
        frame,
        chunks[4],
        " Git Branch (Enter to edit) ",
        &app.settings_modal.sync_branch,
        app.settings_modal.sync_branch_cursor,
        app.settings_modal.sync_editing.branch,
        branch_focused,
        None,
        theme,
    );

    update_sync_tab_cursor(frame, &chunks, app, repo_focused, token_focused, branch_focused);
}

fn update_sync_tab_cursor(
    frame: &mut Frame<'_>,
    chunks: &[Rect],
    app: &App,
    repo_focused: bool,
    token_focused: bool,
    branch_focused: bool,
) {
    if app.settings_modal.sync_editing.repo && repo_focused {
        let cur = saturating_u16(
            app.settings_modal.sync_repo[..app.settings_modal.sync_repo_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((chunks[2].x + 1 + cur, chunks[2].y + 1));
    } else if app.settings_modal.sync_editing.token && token_focused {
        let cur = saturating_u16(
            app.settings_modal.sync_token[..app.settings_modal.sync_token_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((chunks[3].x + 1 + cur, chunks[3].y + 1));
    } else if app.settings_modal.sync_editing.branch && branch_focused {
        let cur = saturating_u16(
            app.settings_modal.sync_branch[..app.settings_modal.sync_branch_cursor]
                .chars()
                .count(),
        );
        frame.set_cursor_position((chunks[4].x + 1 + cur, chunks[4].y + 1));
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn is_transparent_theme(theme: &Theme) -> bool {
    matches!(theme.background, ratatui::style::Color::Reset)
}

fn focused_settings_muted_color(theme: &Theme) -> ratatui::style::Color {
    match (theme.muted, theme.text) {
        (ratatui::style::Color::Rgb(r1, g1, b1), ratatui::style::Color::Rgb(r2, g2, b2)) => {
            let mix = |c1: u8, c2: u8| -> u8 {
                let num = u32::from(c1) * 3 + u32::from(c2);
                u8::try_from(num / 4).unwrap_or(c2)
            };
            ratatui::style::Color::Rgb(mix(r1, r2), mix(g1, g2), mix(b1, b2))
        }
        _ => theme.muted,
    }
}

fn focused_block<'a>(title: &'a str, focused: bool, theme: &Theme) -> Block<'a> {
    let border_style = if focused {
        Style::default().fg(theme.accent)
    } else {
        Style::default().fg(theme.border)
    };
    let title_style = if focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
    };
    let mut block = Block::default()
        .title(Line::styled(title, title_style))
        .borders(Borders::ALL)
        .border_style(border_style);
    if focused {
        block = block
            .border_type(BorderType::Thick)
            .border_set(border::THICK);
    }
    block
}

/// Use the same subdued/active treatment for every settings value.
fn setting_value_style(focused: bool, theme: &Theme) -> Style {
    if focused {
        Style::default().fg(theme.text).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.muted)
    }
}

fn validate_path(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let path = std::path::Path::new(text.trim());
    if path.is_absolute() {
        None
    } else {
        Some("Path must be absolute".to_owned())
    }
}

fn prev_char_boundary(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let mut prev = cursor - 1;
    while prev > 0 && !text.is_char_boundary(prev) {
        prev -= 1;
    }
    prev
}

fn next_char_boundary(text: &str, cursor: usize) -> usize {
    if cursor >= text.len() {
        return text.len();
    }
    let mut next = cursor + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next.min(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_tab_wrapping() {
        assert_eq!(SettingsTab::Theme.next(), SettingsTab::General);
        assert_eq!(SettingsTab::General.next(), SettingsTab::Paths);
        assert_eq!(SettingsTab::Paths.next(), SettingsTab::Plugins);
        assert_eq!(SettingsTab::Plugins.next(), SettingsTab::Sync);
        assert_eq!(SettingsTab::Sync.next(), SettingsTab::Theme);

        assert_eq!(SettingsTab::Theme.prev(), SettingsTab::Sync);
        assert_eq!(SettingsTab::Sync.prev(), SettingsTab::Plugins);
        assert_eq!(SettingsTab::Plugins.prev(), SettingsTab::Paths);
    }

    #[test]
    fn test_staged_config_building() {
        let modal = SettingsModalState {
            startup_page_selected: 1,
            download_path: "/tmp/downloads".into(),
            projects_directory: "/tmp/projects".into(),
            library_entries: vec![
                PathEntryState::new("/home/user/papers".into()),
                PathEntryState::new(String::new()),
            ],
            enabled_plugins: vec!["plugin-a".into()],
            ..SettingsModalState::default()
        };

        let options = vec!["dashboard".into(), "discover".into(), "library".into()];
        let base = Config::default();
        let config = staged_config(&modal, &options, &base);

        assert_eq!(config.startup_page, "discover");
        assert_eq!(config.download_path, Some(PathBuf::from("/tmp/downloads")));
        assert_eq!(
            config.projects_directory,
            Some(PathBuf::from("/tmp/projects"))
        );
        assert_eq!(
            config.library_folders,
            vec![PathBuf::from("/home/user/papers")]
        );
        assert_eq!(config.enabled_plugins, vec!["plugin-a"]);
    }

    #[test]
    fn test_path_validation() {
        assert_eq!(validate_path(""), None);
        assert_eq!(validate_path("/absolute/path"), None);
        assert_eq!(
            validate_path("relative/path"),
            Some("Path must be absolute".to_owned())
        );
    }

    #[test]
    fn settings_text_fields_keep_layout_resolved_shifted_characters() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;

        for character in ['A', '!', '?', '_'] {
            let result = handle_settings_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::SHIFT),
            );
            assert!(matches!(result, SettingsKeyResult::Handled));
            assert!(app.settings_modal.pdf_viewer.ends_with(character));
        }
        assert_eq!(app.settings_modal.pdf_viewer, "A!?_");
    }

    #[test]
    fn test_theme_preview_reverts_on_tab_switch() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Theme;
        app.settings_modal.tab_bar_focused = true;
        app.settings_modal.original_theme = "catppuccin-mocha".into();

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);

        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert!(matches!(
            res,
            SettingsKeyResult::PreviewTheme(reverted) if reverted == "catppuccin-mocha"
        ));
    }

    #[test]
    fn theme_tab_left_arrow_returns_to_sidebar() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Theme;
        app.settings_modal.tab_bar_focused = true;

        let result =
            handle_settings_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));

        assert!(matches!(result, SettingsKeyResult::ReturnToSidebar));
        assert_eq!(app.settings_modal.tab, SettingsTab::Theme);
        assert!(app.settings_modal.tab_bar_focused);
    }

    #[test]
    fn theme_list_left_arrow_returns_to_sidebar() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Theme;
        app.settings_modal.tab_bar_focused = false;

        let result =
            handle_settings_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));

        assert!(matches!(result, SettingsKeyResult::ReturnToSidebar));
        assert_eq!(app.settings_modal.tab, SettingsTab::Theme);
        assert!(!app.settings_modal.tab_bar_focused);
    }

    #[test]
    fn test_theme_list_left_right_cycles_tabs() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Theme;
        app.settings_modal.tab_bar_focused = false; // Focused inside Theme list
        app.settings_modal.original_theme = "catppuccin-mocha".into();

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);

        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert!(app.settings_modal.tab_bar_focused);
        assert!(matches!(
            res,
            SettingsKeyResult::PreviewTheme(reverted) if reverted == "catppuccin-mocha"
        ));
    }

    #[test]
    fn test_quit_key_behavior() {
        let mut app = App::default();
        let key_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);

        // Outside edit mode -> returns SettingsKeyResult::Quit
        let res = handle_settings_key(&mut app, key_q);
        assert!(matches!(res, SettingsKeyResult::Quit));

        // Inside text edit mode -> types 'q' into text input
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;
        app.settings_modal.pdf_viewer = String::new();
        app.settings_modal.pdf_viewer_cursor = 0;

        let res_edit = handle_settings_key(&mut app, key_q);
        assert!(matches!(res_edit, SettingsKeyResult::Handled));
        assert_eq!(app.settings_modal.pdf_viewer, "q");
        assert!(app.settings_modal.general_editing.pdf_viewer);
    }

    #[test]
    fn text_fields_delete_words_with_control_backspace_and_delete() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;
        app.settings_modal.pdf_viewer = "alpha, beta".into();
        app.settings_modal.pdf_viewer_cursor = app.settings_modal.pdf_viewer.len();

        let _ = handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
        );
        assert_eq!(app.settings_modal.pdf_viewer, "alpha, ");

        app.settings_modal.pdf_viewer_cursor = 0;
        let _ = handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
        );
        assert_eq!(app.settings_modal.pdf_viewer, ", ");
    }

    #[test]
    fn slash_opens_discovery_unless_a_settings_text_field_is_being_edited() {
        let mut app = App {
            page: Page::Settings,
            content_focused: true,
            ..App::default()
        };

        let result = handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
        );

        assert!(matches!(result, SettingsKeyResult::Handled));
        assert_eq!(app.page, Page::Discover);
        assert_eq!(app.mode, AppMode::Search);
        assert!(app.content_focused);

        app.page = Page::Settings;
        app.mode = AppMode::Normal;
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;
        app.settings_modal.pdf_viewer.clear();
        app.settings_modal.pdf_viewer_cursor = 0;

        let result = handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
        );

        assert!(matches!(result, SettingsKeyResult::Handled));
        assert_eq!(app.page, Page::Settings);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.settings_modal.pdf_viewer, "/");
    }

    #[test]
    fn test_startup_page_consumes_left_right_without_tab_switch() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::StartupPage;
        app.settings_modal.startup_page_selected = 0;

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);

        // Tab should remain General, while startup_page_selected advances to 1 without saving immediately
        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert_eq!(app.settings_modal.startup_page_selected, 1);
        assert!(matches!(res, SettingsKeyResult::Handled));

        // Pressing Enter applies the selected startup page change
        let key_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let res_enter = handle_settings_key(&mut app, key_enter);
        assert!(matches!(res_enter, SettingsKeyResult::Apply));
    }

    #[test]
    fn test_universal_left_right_tab_cycling() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Sync;
        app.settings_modal.tab_bar_focused = false; // Focused in Sync body

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);

        // Right from Sync wraps around to Theme
        assert_eq!(app.settings_modal.tab, SettingsTab::Theme);
        assert!(app.settings_modal.tab_bar_focused);
        assert!(matches!(res, SettingsKeyResult::Handled));
    }

    #[test]
    fn test_sync_tab_toggle_and_edit() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Sync;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.sync_focus = SyncTabFocus::Enabled;
        assert!(!app.settings_modal.sync_enabled);

        // Space toggles sync_enabled and applies
        let key_space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_space);
        assert!(matches!(res, SettingsKeyResult::Apply));
        assert!(app.settings_modal.sync_enabled);

        // Down moves to Repo
        let key_down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_down);
        assert_eq!(app.settings_modal.sync_focus, SyncTabFocus::Repo);

        // Enter starts editing repo
        let key_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_enter);
        assert!(app.settings_modal.sync_editing.repo);

        // Typing into repo
        app.settings_modal.sync_repo.clear();
        app.settings_modal.sync_repo_cursor = 0;
        let key_m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_m);
        assert_eq!(app.settings_modal.sync_repo, "m");

        // Enter commits edit and applies
        let res_commit = handle_settings_key(&mut app, key_enter);
        assert!(!app.settings_modal.sync_editing.repo);
        assert!(matches!(res_commit, SettingsKeyResult::Apply));
    }

    #[test]
    fn test_immediate_path_edit_apply_and_validation_failure() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Paths;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.paths_focus = PathsTabFocus::DownloadPath;
        app.settings_modal.paths_editing.download_path = true;

        // 1. Valid absolute path edit -> returns SettingsKeyResult::Apply immediately
        app.settings_modal.download_path = "/valid/download/dir".into();
        let key_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let res_valid = handle_settings_key(&mut app, key_enter);
        assert!(matches!(res_valid, SettingsKeyResult::Apply));
        assert_eq!(app.settings_modal.download_path_error, None);
        assert!(!app.settings_modal.paths_editing.download_path);

        // 2. Invalid relative path edit -> returns SettingsKeyResult::Handled, sets inline error
        app.settings_modal.paths_editing.download_path = true;
        app.settings_modal.download_path = "relative/download/dir".into();
        let res_invalid = handle_settings_key(&mut app, key_enter);
        assert!(matches!(res_invalid, SettingsKeyResult::Handled));
        assert_eq!(
            app.settings_modal.download_path_error,
            Some("Path must be absolute".to_string())
        );
    }

    #[test]
    fn test_immediate_library_folder_actions_apply() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::Paths;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.paths_focus = PathsTabFocus::LibraryFolders;
        app.settings_modal.library_entries = vec![
            PathEntryState::new("/home/user/papers1".into()),
            PathEntryState::new("/home/user/papers2".into()),
        ];
        app.settings_modal.library_selected = 0;

        // Delete action 'd' -> returns SettingsKeyResult::Apply immediately
        let key_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
        let res_d = handle_settings_key(&mut app, key_d);
        assert!(matches!(res_d, SettingsKeyResult::Apply));
        assert_eq!(app.settings_modal.library_entries.len(), 1);

        // Reorder action 'J' -> returns SettingsKeyResult::Apply immediately
        app.settings_modal
            .library_entries
            .push(PathEntryState::new("/home/user/papers3".into()));
        app.settings_modal.library_selected = 0;
        let key_j_upper = KeyEvent::new(KeyCode::Char('J'), KeyModifiers::NONE);
        let res_j = handle_settings_key(&mut app, key_j_upper);
        assert!(matches!(res_j, SettingsKeyResult::Apply));
        assert_eq!(
            app.settings_modal.library_entries[0].text,
            "/home/user/papers3"
        );
    }

    #[test]
    fn test_theme_selection_always_syncs_with_applied_theme() {
        let mut app = App::default();
        app.settings_modal.original_theme = "dracula".into();

        // 1. Entering Theme tab should move selection to "dracula"
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = true;
        let key_left = KeyEvent::new(KeyCode::Left, KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_left);

        assert_eq!(app.settings_modal.tab, SettingsTab::Theme);
        assert_eq!(
            Theme::BUILTIN_THEMES.get(app.settings_modal.theme_selected),
            Some(&"dracula")
        );
        let dracula_idx = Theme::BUILTIN_THEMES
            .iter()
            .position(|theme| theme.eq_ignore_ascii_case("dracula"))
            .unwrap_or_default();

        // 2. Previewing another theme (moving down 2 items)
        app.settings_modal.tab_bar_focused = false;
        let key_down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_down);
        assert_eq!(app.settings_modal.theme_selected, dracula_idx + 1);

        // 3. Leaving Theme tab without applying should revert selection back to "dracula"
        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_right);
        assert_eq!(app.settings_modal.theme_selected, dracula_idx);
    }

    #[test]
    fn test_dashboard_keywords_actions_and_validation() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::DashboardKeywords;
        app.settings_modal.keyword_entries = vec![
            PathEntryState::new("quantum computing".into()),
            PathEntryState::new("machine learning".into()),
        ];
        app.settings_modal.keyword_selected = 0;

        // 1. Reorder 'J' -> swaps entries and returns Apply immediately
        let key_j = KeyEvent::new(KeyCode::Char('J'), KeyModifiers::NONE);
        let res_j = handle_settings_key(&mut app, key_j);
        assert!(matches!(res_j, SettingsKeyResult::Apply));
        assert_eq!(
            app.settings_modal.keyword_entries[0].text,
            "machine learning"
        );

        // 2. Add 'a' -> appends empty entry and enters editing
        let key_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_a);
        assert_eq!(app.settings_modal.keyword_entries.len(), 3);
        assert!(app.settings_modal.general_editing.keyword);
        assert_eq!(app.settings_modal.keyword_selected, 2);

        // 3. Submitting empty string -> returns Handled, shows error, stays editing
        let key_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let res_empty = handle_settings_key(&mut app, key_enter);
        assert!(matches!(res_empty, SettingsKeyResult::Handled));
        assert!(app.settings_modal.general_editing.keyword);
        assert_eq!(
            app.settings_modal.keyword_entries[2].error,
            Some("Keyword cannot be empty".to_string())
        );

        // 4. Typing a valid keyword and hitting Enter -> returns Apply and exits editing
        let key_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE);
        let _ = handle_settings_key(&mut app, key_g);
        let res_valid = handle_settings_key(&mut app, key_enter);
        assert!(matches!(res_valid, SettingsKeyResult::Apply));
        assert!(!app.settings_modal.general_editing.keyword);
        assert_eq!(app.settings_modal.keyword_entries[2].text, "g");

        // 5. Delete 'd' -> removes entry and returns Apply
        let key_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);
        let res_d = handle_settings_key(&mut app, key_d);
        assert!(matches!(res_d, SettingsKeyResult::Apply));
        assert_eq!(app.settings_modal.keyword_entries.len(), 2);
    }

    #[test]
    fn test_ctrl_b_shortcut_handling() {
        let mut app = App::default();
        let key_ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);

        // Outside text edit mode -> dispatches Command::TogglePalette and returns Handled
        let res = handle_settings_key(&mut app, key_ctrl_b);
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.mode, AppMode::CommandPalette);

        // Reset mode
        app.mode = AppMode::Normal;

        // Inside text edit mode -> does not interrupt text edit mode
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;

        let _ = handle_settings_key(&mut app, key_ctrl_b);
        assert_ne!(app.mode, AppMode::CommandPalette);
        assert!(app.settings_modal.general_editing.pdf_viewer);
    }

    #[test]
    fn test_question_mark_shortcut_handling() {
        let mut app = App::default();
        let key_question = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT);

        // Outside text edit mode -> dispatches Command::ToggleHelp and returns Handled
        let res = handle_settings_key(&mut app, key_question);
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.mode, AppMode::Help);

        // Reset mode
        app.mode = AppMode::Normal;

        // Inside text edit mode -> types '?' into text box instead of toggling Help
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::PdfViewer;
        app.settings_modal.general_editing.pdf_viewer = true;
        app.settings_modal.pdf_viewer = "zathura".to_string();
        app.settings_modal.pdf_viewer_cursor = 7;

        let _ = handle_settings_key(&mut app, key_question);
        assert_ne!(app.mode, AppMode::Help);
        assert!(app.settings_modal.general_editing.pdf_viewer);
        assert_eq!(app.settings_modal.pdf_viewer, "zathura?");
    }

    #[test]
    fn test_default_project_compiler_left_right_arrow_keys() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::DefaultProjectCompiler;
        app.settings_modal.default_project_compiler = "latex".to_string();

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);

        // Arrow key should cycle compiler to "typst", stay on General tab, and return Handled
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert_eq!(app.settings_modal.default_project_compiler, "typst");

        let key_left = KeyEvent::new(KeyCode::Left, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_left);

        // Arrow key should cycle compiler back to "latex", stay on General tab, and return Handled
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert_eq!(app.settings_modal.default_project_compiler, "latex");
    }

    #[test]
    fn test_transparent_background_toggle_and_staging() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::TransparentBackground;
        assert!(!app.settings_modal.transparent_background);

        let key_right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_right);
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert!(app.settings_modal.transparent_background);

        let base = Config::default();
        let staged = staged_config(&app.settings_modal, &app.startup_page_options, &base);
        assert!(staged.transparent_background);

        let key_space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        let res = handle_settings_key(&mut app, key_space);
        assert!(matches!(res, SettingsKeyResult::Apply));
        assert!(!app.settings_modal.transparent_background);
    }

    #[test]
    fn test_pdf_dark_mode_toggle_navigation_and_staging() {
        let mut app = App::default();
        app.settings_modal.tab = SettingsTab::General;
        app.settings_modal.tab_bar_focused = false;
        app.settings_modal.general_focus = GeneralTabFocus::TransparentBackground;
        assert!(!app.settings_modal.pdf_dark_mode);

        // Down from TransparentBackground focuses PdfDarkMode
        let _ = handle_settings_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.settings_modal.general_focus,
            GeneralTabFocus::PdfDarkMode
        );

        // Right arrow toggles staged pdf_dark_mode without switching tabs
        let res = handle_settings_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(res, SettingsKeyResult::Handled));
        assert_eq!(app.settings_modal.tab, SettingsTab::General);
        assert!(app.settings_modal.pdf_dark_mode);

        let base = Config::default();
        let staged = staged_config(&app.settings_modal, &app.startup_page_options, &base);
        assert!(staged.pdf_dark_mode);

        // Space toggles and immediately returns Apply
        let res = handle_settings_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert!(matches!(res, SettingsKeyResult::Apply));
        assert!(!app.settings_modal.pdf_dark_mode);

        // Down moves to EnabledPlugins, Up returns to PdfDarkMode
        let _ = handle_settings_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.settings_modal.general_focus,
            GeneralTabFocus::EnabledPlugins
        );
        let _ = handle_settings_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(
            app.settings_modal.general_focus,
            GeneralTabFocus::PdfDarkMode
        );
    }
}
