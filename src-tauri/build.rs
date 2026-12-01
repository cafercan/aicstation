/// The app's own IPC commands. Declared in the AppManifest so each one gets
/// an `allow-<command>` permission and the ACL gates it like a plugin command;
/// capabilities/default.json grants exactly these to the main window.
/// Must list every command of `generate_handler!` in main.rs (config_guard).
const COMMANDS: &[&str] = &[
    "get_snapshot",
    "get_session_detail",
    "get_conversation_page",
    "get_conversation_since",
    "get_session_commands",
    "get_session_files",
    "get_conversation_image",
    "get_history",
    "get_today",
    "open_folder",
    "pty_spawn",
    "pty_spawn_resume",
    "adopt_session",
    "send_to_session",
    "paste_image_to_session",
    "open_system_terminal_in",
    "delete_session",
    "remove_session_image",
    "open_remote_control",
    "pty_write",
    "pty_resize",
    "pty_kill",
    "pty_list",
    "open_system_terminal",
    "list_shells",
    "butaglyph_info",
    "butaglyph_preview",
    "open_butaglyph_editor",
    "focus_session_tab",
    "get_settings",
    "set_settings",
    "set_focus_context",
    "hide_to_tray",
    "search_history",
    "cancel_search",
    "claude_status",
    "set_usage_bridge",
    "git_dirty",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build script failed")
}
