//! list_alerts - the elevated-layer windows that `list_windows` hides.
//!
//! `list_windows` only reports layer-0 windows. System alerts, modal dialogs,
//! TCC prompts, popovers, notification banners and menus all sit above layer 0,
//! so an agent never gets a window_id for them and can't inspect or click them.
//! This tool returns the complement: non-layer-0 windows, in the same record
//! shape plus `layer_kind`, so the usual flow still works:
//! list_alerts -> get_window_state(pid, window_id) -> click.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

use super::list_windows::window_record_json;

pub struct ListAlertsTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "list_alerts".into(),
        description: "List elevated-layer windows that `list_windows` omits: system alerts, \
            modal dialogs, permission/security prompts, popovers, notification banners and \
            menus. `list_windows` only returns layer-0 (normal app) windows, so those never \
            show up there. Use this tool to find their window_id, then call \
            get_window_state(pid, window_id) to read the buttons and click to act on them.\n\n\
            Per-record fields match list_windows (window_id, pid, app_name, title, bounds, \
            z_index, is_on_screen, space fields) plus layer (raw kCGWindowLayer) and \
            layer_kind (normal/floating/modal_panel/utility/dock/main_menu/status/\
            popup_menu/overlay/elevated/below_normal; a best-effort hint, modal_panel is \
            usually a real dialog). Space fields are always null here: the any-layer \
            enumeration skips the Spaces lookup.\n\n\
            Defaults to on-screen windows only, since a live alert is virtually always \
            on-screen. Set include_offscreen=true to also include hidden ones.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Optional pid filter. When set, only this pid's windows are returned."
                },
                "include_offscreen": {
                    "type": "boolean",
                    "description": "When true, also include windows not currently on-screen. Default false."
                },
                "include_menus": {
                    "type": "boolean",
                    "description": "When true, include transient menu/menubar windows (layer_kind main_menu/popup_menu). Default false; they are noisy and rarely the alert you want."
                }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[async_trait]
impl Tool for ListAlertsTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid_filter: Option<i32> = args.opt_i64("pid").map(|v| v as i32);
        let include_offscreen = args.bool_or("include_offscreen", false);
        let include_menus = args.bool_or("include_menus", false);

        let mut windows = if include_offscreen {
            crate::windows::all_windows_any_layer()
        } else {
            crate::windows::visible_windows_any_layer()
        };

        // complement of list_windows
        windows.retain(|w| w.layer != 0);

        if let Some(pid) = pid_filter {
            windows.retain(|w| w.pid == pid);
        }

        if !include_menus {
            windows.retain(|w| !is_menu_layer(w.layer));
        }

        let windows_json: Vec<Value> = windows.iter().map(alert_record_json).collect();

        ToolResult::text(format!(
            "Found {} alert/elevated window(s).",
            windows_json.len()
        ))
        .with_structured(serde_json::json!({
            "windows": windows_json,
            "current_space_id": null
        }))
    }
}

fn is_menu_layer(layer: i32) -> bool {
    matches!(
        crate::windows::classify_layer(layer),
        "main_menu" | "popup_menu"
    )
}

fn alert_record_json(w: &crate::windows::WindowInfo) -> Value {
    let mut record = window_record_json(w);
    record["layer_kind"] = Value::from(crate::windows::classify_layer(w.layer));
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_record_adds_layer_kind() {
        let window = crate::windows::WindowInfo {
            window_id: 7,
            pid: 99,
            app_name: "iTerm2".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 200.0,
            },
            layer: 8,
            z_index: 3,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        };

        let record = alert_record_json(&window);
        assert_eq!(record["layer"], serde_json::json!(8));
        assert_eq!(record["layer_kind"], serde_json::json!("modal_panel"));
        assert_eq!(record["window_id"], serde_json::json!(7));
    }

    #[test]
    fn menu_layers_are_filtered_by_default() {
        assert!(is_menu_layer(24));
        assert!(is_menu_layer(101));
        assert!(!is_menu_layer(8));
    }
}
