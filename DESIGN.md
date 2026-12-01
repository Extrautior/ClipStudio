---
name: NoiseToggle
description: Native Windows tray utility for audio switching, app rules, Wave Link and integrations.
colors:
  window: "#111214"
  sidebar: "#17181B"
  card: "#1E1F23"
  field: "#25262A"
  hover: "#2E3034"
  selected: "#383A3F"
  border: "#25262B"
  field-border: "#34363B"
  primary-text: "#ECEDEF"
  secondary-text: "#A1A4AB"
  faint-text: "#6E7178"
  accent: "#DADDE2"
  on-accent: "#121315"
  focus: "#C8CCD2"
  error: "#E0796F"
  success: "#86B894"
  warning: "#D6B56E"
---

# NoiseToggle UI

## Overview

Since 2026-12-01 the NoiseToggle tray menu, settings window and auxiliary dialogs share Clip Studio's graphite design system (see the Clip Studio section below). The layout of the earlier NoiseToggle design is kept: a left category rail (General, App rules, Wave Link, Integrations), one aligned content column, and Apply and Cancel at the lower right. Its blue accents are replaced by Clip Studio's tokens. Tokens live in `crates/noisetoggle-presentation/src/settings_general.rs` (`palette`). Paint code must not hard-code colours.

## Colors

Surfaces are separated by tone rather than borders: window `#111214`, then rail `#17181B`, then cards and menus `#1E1F23`, then controls `#25262A`. Silver `#DADDE2` is the only accent. It marks the primary action, switch-on, the selected-category indicator and progress, and any text drawn on it uses `#121315`. Focus is a 1.5 px `#C8CCD2` ring. Use semantic colours only for verified states. No blue, purple, neon, gradients or glow.

## Typography

Segoe UI Variable Text, falling back to Segoe UI. Sizes: 20 semibold page titles, 15 semibold section titles, 13 body text and buttons, and 12 for meta text (the minimum).

## Layout

4 DIP base unit. Spacing is 8 within a group, 12–16 between groups and 24 between sections. Radii are 4, 6 and 8, and controls are 30 high (26 when dense). Icons are monochrome outlines with a single stroke weight.

## Components

- **Tray popup:** two status rows (mode and hotkey, Wave Link), then the quick actions (Toggle now, Show Wave Link HUD, Open Clip Studio, Settings…), then switches (Use iCUE, Start with Windows), then an **Integrations ›** submenu, then Exit. The submenu opens on hover after a short delay, or immediately on a click, Enter or the Right arrow key. It flips sides and is clamped to the monitor's work area. Its items activate only on a deliberate click or Enter.
- **Settings rows:** the label and description sit on the left and the control on the right. Apply and Cancel act only on the draft settings. The maintenance actions on the Integrations page run immediately, are not affected by Apply or Cancel, and ask for confirmation before anything destructive (restoring a backup).
- **Integrations:** the tray submenu and the Settings page call one host implementation (`settings_integrations::IntegrationActions`, implemented in `crates/noisetoggle/src/integrations_service.rs`). Statuses come only from reliable read-only detection. When detection is unreliable, the state is shown as not detected.
- Every interactive element has hover, pressed, focus, disabled and (where relevant) selected or checked states.

## Do's and Don'ts

- The floating Wave Link HUD keeps its own paint, text, resources and timing. Do not restyle it.
- Nothing animates or polls while no window is visible.
## Clip Studio

Clip Studio uses its own design system, separate from the NoiseToggle settings/tray palette above. It is implemented in `crates/noisetoggle-clip-studio/src/ui/theme.rs` (tokens and components), `ui/icons.rs` (Phosphor outline icons, MIT) and `ui/chrome.rs` (title bar, toast). Every screen draws with those helpers. Local one-off colours, fonts, corner radii or button styles are not allowed; legacy constants in `ui.rs` alias the tokens.

### Direction (pinned by the user's mockup, 2026-11-30)

A quiet, matte graphite gameplay clip editor. Medal's simplicity, CapCut's direct editing, Linear's typographic discipline. The footage is the only colourful thing on screen. Someone who has never used a video editor understands it without instructions.

Hierarchy, in order: video preview → timeline → the selected tool's inspector → secondary actions → advanced options on request.

### Colour

- Surfaces by tone, not borders: `BG #111214` (chrome, workspace, pages) → `PANEL #17181B` (tool rail, inspector, timeline, sidebars) → `RAISED #1E1F23` (menus, dialogs, toasts). Controls: `CONTROL #25262A`, hover `#2E3034`, pressed/selected `#383A3F`. Text fields are an inset `FIELD #0F1012`. Video stage `STAGE #0A0A0B`.
- Text: `TEXT #ECEDEF`, `TEXT_MUTED #A1A4AB` for secondary, `TEXT_FAINT #6E7178` only for disabled and ruler minor ticks.
- Silver `ACCENT #DADDE2` is the only accent: the one primary action per surface (silver fill, dark text), the playhead, the active destination/tool indicator, switch-on, progress and focus rings. No blue, purple, neon, glow or gradients anywhere.
- Semantic: `DANGER #E0796F`, `SUCCESS #86B894` (verified success only), `WARNING #D6B56E`.
- Object hues, desaturated, for edges, waveforms and small marks (fills at ~20–30 % alpha via `tint`): video slate `#8C96A3`, text ochre `#B49A6A`, blur steel `#7E9AAE`; audio: all `#A7ACB4`, game `#7F9BB8`, Discord `#9C93C4`, mic `#8DB596`, other `#B5A27E` (`theme::audio_hue(name)`).

### Type

Segoe UI (system) with Segoe UI Semibold for emphasis; figures are tabular. Scale: 12 small/meta (minimum anywhere), 13 body/labels/buttons, 15 semibold section titles, 20 semibold page titles. No all-caps section labels, no eyebrows, no monospace except file paths.

### Space and shape

4 px base; 8 inside groups, 12–16 between groups, 24 between sections. Radii 4 (small), 6 (controls), 8 (menus, cards, preview). Control height 30, dense 26. Title bar 44. Tool rail 68 wide. Inspector 300 wide.

### Components (theme.rs)

`primary_button` (one per surface), `secondary_button`, `ghost_button`, `danger_button`, `button_with(kind, icon, label)`, `icon_button` (tooltip = accessible name), `switch`/`switch_row`, `slider` (thin track, round thumb, arrow keys), `segmented`, `search_field`, `section_title`, `field_row`, `detail_row`, `disclosure` (Advanced), `inspector_header`, `badge`, `menu_item`/`menu_item_danger`, `empty_state`, `spinner`, `progress_bar`, `divider`, `paint_icon`, `focus_ring`. Every interactive element has hover, pressed, focus (1.5 px silver ring), disabled and, where relevant, selected states.

### Shell

Integrated title bar (`window_chrome.rs` subclass keeps native resize, Snap, Snap Layouts on the maximize button, double-click maximize, system menu, DPI): app icon, "NoiseToggle Clip Studio", destinations Library · Editor · Uploads · Settings (icon + label, active = text + 2 px silver underline), custom minimize/maximize/close. No permanent status bar: status appears as a toast at the bottom centre; errors persist until dismissed.

### Editor

- Command bar (48, BG): ghost "← Library", recording title (semibold, truncated) with one muted line "Edited 0:39 · Original 8:42"; right side Undo/Redo icon buttons, Save, an overflow "…" menu for rare actions, primary "Export & Share".
- Tool rail (left, 68, PANEL): Trim, Audio, Text, Blur, Crop, Speed — icon over 12 px label; selected = pressed fill + TEXT.
- Preview: largest region, STAGE, rounded 8, no frame. Transport directly under it: play/pause, frame step, tabular "0:00.000 / 0:39.723", thin scrub bar, "Preview 1×" (playback-only speed, labelled as such), volume, fullscreen.
- Inspector (right, 300, PANEL, collapsible): header icon + tool name + hide button; only the selected tool's controls; precise numbers behind "Advanced". One-line hints at most, tooltips for the rest.
- Timeline (bottom, PANEL, resizable): one dense toolbar (Split, Delete, move ←/→, Snap, zoom −/slider/+, Fit), ruler, track header column with icon + plain-language label + eye/M/S, tracks Text, Blur, Video, Audio. Audio sources are collapsed into one "Audio" row by default with a chevron to expand individual sources. Playhead and selection are silver; gaps are hatched.

### Library

Thumbnail grid first (16:9, duration badge bottom-right on the image, favourite star top-right on hover/when set), title below (13 semibold, one line) and one muted meta line (game · date). Toolbar: page title + count, search, filter and sort dropdowns, grid/list toggle, Import. Sidebar of scopes (All, Favorites, Recent, folders) is quiet text rows. Details open in a collapsible right panel only when a recording is selected; "Edit" is the primary action there and double-click opens the editor.

### Export, Uploads, Settings

- Export dialog leads with a preset choice (Original / High / Balanced / Smaller) and a one-line summary of resolution · fps · codec · estimated size; destination (Save to disk / Save and share to Fireshare); encoding details behind Advanced. One primary button.
- Uploads: rows with thumbnail, title, state (Uploading with progress, Processing, Ready, Failed), and actions Copy link, Open, Retry, Cancel where supported; a teaching empty state.
- Settings: left category list (General, Recording folders, Playback, Export, Fireshare, Advanced), one column of content max ~640 wide, rows label/description left and control right, Apply semantics unchanged.

### Motion

150–250 ms state transitions only (switch knob, hover). No entrance choreography.
