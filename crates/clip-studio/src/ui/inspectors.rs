use super::icons;
use super::theme;
use super::*;
use eframe::egui::{pos2, vec2};

pub(super) fn trim_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(index) = studio.selected_segment else {
        ui.label(theme::small_text("Select a timeline section."));
        return;
    };
    let Some((segment, timeline_span)) = studio.project.as_ref().and_then(|project| {
        project.segments.get(index).cloned().map(|segment| {
            let span = project
                .timeline_map()
                .spans
                .into_iter()
                .find(|span| span.segment_index == index);
            (segment, span)
        })
    }) else {
        return;
    };
    ui.label(
        RichText::new("Trim")
            .font(theme::semibold(theme::SIZE_SMALL))
            .color(theme::TEXT),
    );
    if let Some(span) = timeline_span {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{} – {} · {}",
                    preview_time(span.timeline_start_ms),
                    preview_time(span.timeline_end_ms),
                    format_duration(span.timeline_end_ms.saturating_sub(span.timeline_start_ms))
                ))
                .font(theme::timecode(theme::SIZE_BODY))
                .color(theme::TEXT),
            )
            .truncate(),
        )
        .on_hover_text("Position and duration in the edited timeline");
    }
    let maximum = segment.source_duration_ms.max(segment.end_ms).max(1);
    let mut start = segment.start_ms;
    let mut end = segment.end_ms;
    theme::section_title(ui, "Source range");
    let changed = timecode_range_editor(ui, &mut start, &mut end, maximum, "trim-range");
    ui.label(theme::small_text(format!(
        "Edited timeline duration {}",
        format_duration(segment.timeline_duration_ms())
    )))
    .on_hover_text("Duration in the edited timeline after speed and neighboring edits");
    if theme::secondary_button(ui, "Preview selected section").clicked() {
        studio.playhead_ms = segment.start_ms;
        studio.preview_selected_section();
    }
    if studio
        .project
        .as_ref()
        .is_some_and(|project| index + 1 < project.segments.len())
        && theme::ghost_button(ui, "Dip to black at next cut").clicked()
        && let Some(project) = &mut studio.project
    {
        match project.set_dip_to_black(index, 250) {
            Ok(()) => {
                studio.save_editor_now();
                studio.set_success("Added a 0.5 second dip to black at the next cut".to_owned());
            }
            Err(error) => studio.set_error(error),
        }
    }
    if changed && let Some(project) = &mut studio.project {
        let result = project.edit_segment(index, |segment| {
            segment.start_ms = start;
            segment.end_ms = end;
            Ok(())
        });
        match result {
            Ok(()) => studio.save_editor_now(),
            Err(error) => studio.set_error(error),
        }
    }
}

pub(super) fn font_inventory(ui: &egui::Ui) -> (Option<Arc<Vec<String>>>, bool) {
    let inventory = FONT_INVENTORY.get_or_init(|| Mutex::new(FontInventory::default()));
    let mut inventory = inventory
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if inventory.families.is_none()
        && let Some(receiver) = inventory.pending.as_ref()
    {
        match receiver.try_recv() {
            Ok(families) => {
                inventory.families = Some(Arc::new(normalize_font_families(families)));
                inventory.pending = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                inventory.families = Some(Arc::new(vec![FALLBACK_FONT_FAMILY.to_owned()]));
                inventory.pending = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    if inventory.families.is_none() && inventory.pending.is_none() {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(noisetoggle_clip_studio::fonts::installed_font_families());
        });
        inventory.pending = Some(receiver);
    }

    let families = inventory.families.clone();
    let loading = families.is_none();
    drop(inventory);
    if loading {
        ui.ctx().request_repaint_after(Duration::from_millis(120));
    }
    (families, loading)
}

pub(super) fn normalize_font_families(mut families: Vec<String>) -> Vec<String> {
    families.retain(|family| font_family_is_export_safe(family));
    families.sort_by_key(|family| family.to_lowercase());
    families.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    if !families
        .iter()
        .any(|family| family.eq_ignore_ascii_case(FALLBACK_FONT_FAMILY))
    {
        families.push(FALLBACK_FONT_FAMILY.to_owned());
        families.sort_by_key(|family| family.to_lowercase());
    }
    families
}

pub(super) fn font_family_is_export_safe(font_family: &str) -> bool {
    let font_family = font_family.trim();
    !font_family.is_empty()
        && !font_family
            .chars()
            .any(|ch| matches!(ch, ',' | '\r' | '\n') || ch.is_control())
}

fn font_popup_row(
    ui: &mut egui::Ui,
    label: &str,
    highlighted: bool,
    current: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let accessible = if current {
        format!("{label}, current font")
    } else {
        label.to_owned()
    };
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            true,
            highlighted,
            accessible.clone(),
        )
    });
    if ui.is_rect_visible(rect) {
        let fill = if highlighted {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R_SM), fill);
        ui.painter().text(
            pos2(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::body(),
            theme::TEXT,
        );
        if current {
            theme::paint_icon(
                ui.painter(),
                pos2(rect.right() - 14.0, rect.center().y),
                icons::CHECK,
                15.0,
                theme::ACCENT,
            );
        }
        theme::focus_ring(ui, &response);
    }
    response
}

pub(super) fn font_family_picker(ui: &mut egui::Ui, font_family: &mut String) -> bool {
    let (families, loading) = font_inventory(ui);
    let current_installed = families.as_ref().is_none_or(|families| {
        families
            .iter()
            .any(|family| family.eq_ignore_ascii_case(font_family))
    });

    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), theme::H), Sense::click());
    let popup_id = egui::Popup::default_response_id(&response);
    let was_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    if ui.is_rect_visible(rect) {
        let fill = if was_open || response.hovered() {
            theme::CONTROL
        } else {
            theme::FIELD
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R), fill);
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::same(theme::R),
            Stroke::new(1.0_f32, theme::LINE_STRONG),
            egui::StrokeKind::Inside,
        );
        let text_color = if current_installed {
            theme::TEXT
        } else {
            theme::DANGER
        };
        let galley = ui
            .painter()
            .layout_no_wrap(font_family.clone(), theme::body(), text_color);
        let text_rect = egui::Rect::from_min_max(
            pos2(rect.left() + 10.0, rect.top()),
            pos2(rect.right() - 32.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_rect).galley(
            pos2(text_rect.left(), rect.center().y - galley.size().y / 2.0),
            galley,
            text_color,
        );
        theme::paint_icon(
            ui.painter(),
            pos2(rect.right() - 16.0, rect.center().y),
            icons::CARET_DOWN,
            14.0,
            if was_open {
                theme::ACCENT
            } else {
                theme::TEXT_MUTED
            },
        );
        if was_open {
            ui.painter().rect_stroke(
                rect.expand(1.0),
                egui::CornerRadius::same(theme::R + 1),
                Stroke::new(1.0_f32, theme::ACCENT),
                egui::StrokeKind::Outside,
            );
        } else {
            theme::focus_ring(ui, &response);
        }
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::ComboBox,
            true,
            format!("Font family, {font_family}"),
        )
    });
    let response = response.on_hover_text(if loading {
        "Loading installed Windows font families…"
    } else {
        "Search installed Windows font families"
    });
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked() && !was_open {
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new(FONT_QUERY_ID), String::new());
            data.insert_temp(egui::Id::new(FONT_INITIAL_FOCUS_ID), false);
            let highlight = families
                .as_ref()
                .and_then(|families| {
                    families
                        .iter()
                        .position(|family| family.eq_ignore_ascii_case(font_family))
                })
                .unwrap_or(0);
            data.insert_temp(egui::Id::new(FONT_HIGHLIGHT_ID), highlight);
        });
    }

    let mut changed = false;
    let mut query = ui
        .ctx()
        .data_mut(|data| data.get_temp::<String>(egui::Id::new(FONT_QUERY_ID)))
        .unwrap_or_default();
    let mut highlighted = ui
        .ctx()
        .data_mut(|data| data.get_temp::<usize>(egui::Id::new(FONT_HIGHLIGHT_ID)))
        .unwrap_or(0);
    let popup_response = egui::Popup::from_toggle_button_response(&response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(response.rect.width().max(252.0))
        .layout(Layout::top_down_justified(Align::Min))
        .frame(
            egui::Frame::popup(ui.style())
                .fill(theme::RAISED)
                .stroke(Stroke::new(1.0_f32, theme::LINE_STRONG))
                .corner_radius(egui::CornerRadius::same(theme::R_LG))
                .inner_margin(Margin::same(theme::S2 as i8)),
        )
        .show(|ui| {
            ui.set_min_width(response.rect.width().max(236.0));
            ui.label(theme::small_text("Installed fonts"));
            let search = ui.add(
                egui::TextEdit::singleline(&mut query)
                    .id(egui::Id::new(FONT_QUERY_ID))
                    .hint_text("Search fonts")
                    .desired_width(f32::INFINITY),
            );
            let request_initial_focus = !ui
                .ctx()
                .data(|data| data.get_temp::<bool>(egui::Id::new(FONT_INITIAL_FOCUS_ID)))
                .unwrap_or(false);
            if request_initial_focus {
                search.request_focus();
                ui.ctx().data_mut(|data| {
                    data.insert_temp(egui::Id::new(FONT_INITIAL_FOCUS_ID), true);
                });
            }
            if search.changed() {
                highlighted = 0;
            }
            search.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::TextEdit,
                    true,
                    "Search installed fonts",
                )
            });

            let Some(families) = families.as_ref() else {
                ui.horizontal(|ui| {
                    theme::spinner(ui, 16.0);
                    ui.label(theme::small_text("Loading installed fonts…"));
                });
                return;
            };
            let query_lower = query.trim().to_lowercase();
            let filtered = families
                .iter()
                .filter(|family| {
                    query_lower.is_empty() || family.to_lowercase().contains(&query_lower)
                })
                .collect::<Vec<_>>();
            highlighted = highlighted.min(filtered.len().saturating_sub(1));
            if filtered.is_empty() {
                ui.label(theme::small_text("No installed fonts match that search."));
                if theme::ghost_button(ui, "Clear search").clicked() {
                    query.clear();
                    highlighted = 0;
                }
                return;
            }

            if ui.input(|input| input.key_pressed(egui::Key::ArrowDown)) {
                highlighted = (highlighted + 1).min(filtered.len() - 1);
            }
            if ui.input(|input| input.key_pressed(egui::Key::ArrowUp)) {
                highlighted = highlighted.saturating_sub(1);
            }
            let choose_highlighted =
                ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let mut picked = None;
            egui::ScrollArea::vertical()
                .max_height(252.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (index, family) in filtered.iter().enumerate() {
                        let selected = highlighted == index;
                        let current = family.eq_ignore_ascii_case(font_family);
                        let response = font_popup_row(ui, family.as_str(), selected, current);
                        if selected {
                            response.scroll_to_me(Some(Align::Center));
                        }
                        if response.clicked() || (choose_highlighted && selected) {
                            picked = Some(family.to_string());
                        }
                    }
                });
            if let Some(picked) = picked {
                *font_family = picked;
                changed = true;
                ui.close();
            }
        });
    ui.ctx().data_mut(|data| match popup_response {
        Some(popup) => {
            data.insert_temp(egui::Id::new(FONT_POPUP_RECT_ID), popup.response.rect);
        }
        None => {
            data.remove::<egui::Rect>(egui::Id::new(FONT_POPUP_RECT_ID));
        }
    });
    ui.ctx().data_mut(|data| {
        data.insert_temp(egui::Id::new(FONT_QUERY_ID), query);
        data.insert_temp(egui::Id::new(FONT_HIGHLIGHT_ID), highlighted);
    });
    if was_open && !egui::Popup::is_id_open(ui.ctx(), popup_id) {
        ui.memory_mut(|memory| memory.request_focus(response.id));
    }

    if !font_family_is_export_safe(font_family) {
        ui.label(
            RichText::new("This font name can't be encoded for export.")
                .font(theme::small())
                .color(theme::DANGER),
        )
        .on_hover_text(
            "The saved font name contains characters the ASS preview cannot encode. Choose another installed font.",
        );
    } else if !loading && !current_installed {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Font not installed on this PC.")
                    .font(theme::small())
                    .color(theme::DANGER),
            );
            if theme::ghost_button(ui, "Use Segoe UI").clicked() {
                *font_family = FALLBACK_FONT_FAMILY.to_owned();
                changed = true;
            }
        });
    }
    changed
}

/// Compact selectable row used for caption and blur-region lists.
fn list_row(
    ui: &mut egui::Ui,
    glyph: Option<&str>,
    label: &str,
    selected: bool,
    width: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, label)
    });
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            theme::CONTROL_ACTIVE
        } else if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme::R_SM), fill);
        let mut left = rect.left() + 10.0;
        if let Some(glyph) = glyph {
            theme::paint_icon(
                ui.painter(),
                pos2(left + 7.0, rect.center().y),
                glyph,
                15.0,
                theme::TEXT_MUTED,
            );
            left += 24.0;
        }
        let galley = ui
            .painter()
            .layout_no_wrap(label.to_owned(), theme::body(), theme::TEXT);
        let text_rect = egui::Rect::from_min_max(
            pos2(left, rect.top()),
            pos2(rect.right() - 8.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(text_rect).galley(
            pos2(left, rect.center().y - galley.size().y / 2.0),
            galley,
            theme::TEXT,
        );
        theme::focus_ring(ui, &response);
    }
    response
}

fn color_row(ui: &mut egui::Ui, label: &str, color: &mut [u8; 4]) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        theme::sized_label(ui, [64.0, 20.0], egui::Label::new(theme::small_text(label)));
        let mut value = Color32::from_rgba_unmultiplied(color[0], color[1], color[2], color[3]);
        if ui
            .color_edit_button_srgba(&mut value)
            .on_hover_text(label)
            .changed()
        {
            *color = value.to_array();
            changed = true;
        }
    });
    changed
}

fn fraction_row(ui: &mut egui::Ui, label: &str, value: &mut f64) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        theme::sized_label(ui, [84.0, 20.0], egui::Label::new(theme::small_text(label)));
        let mut slider_value = *value as f32;
        let width = (ui.available_width() - 52.0).max(60.0);
        if theme::slider(ui, &mut slider_value, 0.0..=1.0, width).changed() {
            *value = f64::from(slider_value);
            changed = true;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:.0}%", *value * 100.0))
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            );
        });
    });
    changed
}

fn value_slider_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    minimum: f32,
    maximum: f32,
    decimals: usize,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        theme::sized_label(ui, [84.0, 20.0], egui::Label::new(theme::small_text(label)));
        let mut slider_value = *value as f32;
        let width = (ui.available_width() - 52.0).max(60.0);
        if theme::slider(ui, &mut slider_value, minimum..=maximum, width).changed() {
            *value = f64::from(slider_value);
            changed = true;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{:.1$}", *value, decimals))
                    .font(theme::small())
                    .color(theme::TEXT_MUTED),
            );
        });
    });
    changed
}

fn alignment_segmented(ui: &mut egui::Ui, value: &mut TextAlignment) -> bool {
    let options = [
        (TextAlignment::Left, icons::TEXT_ALIGN_LEFT, "Align left"),
        (
            TextAlignment::Center,
            icons::TEXT_ALIGN_CENTER,
            "Align center",
        ),
        (TextAlignment::Right, icons::TEXT_ALIGN_RIGHT, "Align right"),
    ];
    let segment = 30.0;
    let total = segment * options.len() as f32 + 4.0;
    let (outer, _) = ui.allocate_exact_size(vec2(total, theme::H_SM), Sense::hover());
    ui.painter()
        .rect_filled(outer, egui::CornerRadius::same(theme::R), theme::CONTROL);
    let mut changed = false;
    for (index, (option, glyph, tooltip)) in options.into_iter().enumerate() {
        let rect = egui::Rect::from_min_size(
            pos2(
                outer.left() + 2.0 + index as f32 * segment,
                outer.top() + 2.0,
            ),
            vec2(segment, theme::H_SM - 4.0),
        );
        let response = ui.interact(rect, ui.id().with(("text-align", index)), Sense::click());
        let selected = *value == option;
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::RadioButton, true, selected, tooltip)
        });
        if response.clicked() && !selected {
            *value = option;
            changed = true;
        }
        if response.hovered() || selected {
            ui.painter().rect_filled(
                rect,
                egui::CornerRadius::same(theme::R_SM),
                if selected {
                    theme::CONTROL_ACTIVE
                } else {
                    theme::CONTROL_HOVER
                },
            );
        }
        theme::paint_icon(
            ui.painter(),
            rect.center(),
            glyph,
            15.0,
            if selected {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            },
        );
        theme::focus_ring(ui, &response);
    }
    changed
}

pub(super) fn text_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(project) = &studio.project else {
        return;
    };
    let overlays = project.overlays.clone();
    let project_duration = project.duration_ms().max(1);
    if overlays.is_empty() {
        return;
    }
    let show_overlay_list = overlays.len() > 1 || studio.selected_overlay.is_none();
    if show_overlay_list {
        ui.label(theme::small_text("Captions"));
        for overlay in overlays.iter() {
            let label = if overlay.text.is_empty() {
                "Untitled text".to_owned()
            } else {
                overlay.text.lines().next().unwrap_or_default().to_owned()
            };
            let width = ui.available_width();
            if list_row(
                ui,
                Some(icons::TEXT_T),
                &label,
                studio.selected_overlay == Some(overlay.id),
                width,
            )
            .clicked()
            {
                studio.selected_overlay = Some(overlay.id);
            }
        }
        ui.add_space(theme::S2);
    }
    let Some(id) = studio.selected_overlay else {
        return;
    };
    let Some(overlay) = studio
        .project
        .as_ref()
        .and_then(|project| project.overlays.iter().find(|overlay| overlay.id == id))
        .cloned()
    else {
        return;
    };
    let mut edited = overlay.clone();
    let text_response = ui.add(
        egui::TextEdit::multiline(&mut edited.text)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text("Caption text"),
    );
    let mut changed = text_response.on_hover_text("Caption text").changed();

    theme::section_title(ui, "Style");
    ui.label(theme::small_text("Font"));
    changed |= font_family_picker(ui, &mut edited.font_family);

    ui.horizontal(|ui| {
        theme::sized_label(
            ui,
            [44.0, 20.0],
            egui::Label::new(theme::small_text("Size")),
        );
        let mut size = edited.font_size.clamp(MIN_TEXT_FONT_SIZE, 160) as f32;
        let width = (ui.available_width() - 76.0).max(70.0);
        if theme::slider(ui, &mut size, MIN_TEXT_FONT_SIZE as f32..=160.0, width)
            .on_hover_text("Drag for common text sizes")
            .changed()
        {
            edited.font_size = (size.round() as u32).clamp(MIN_TEXT_FONT_SIZE, 160);
            changed = true;
        }
        changed |= ui
            .add_sized(
                [72.0, 24.0],
                egui::DragValue::new(&mut edited.font_size)
                    .range(MIN_TEXT_FONT_SIZE..=MAX_TEXT_FONT_SIZE)
                    .clamp_existing_to_range(false)
                    .speed(1)
                    .suffix(" px"),
            )
            .on_hover_text(format!(
                "Type an exact font size from {MIN_TEXT_FONT_SIZE} to {MAX_TEXT_FONT_SIZE} pixels"
            ))
            .changed();
    });

    changed |= color_row(ui, "Color", &mut edited.color);
    ui.horizontal(|ui| {
        ui.label(theme::small_text("Align"));
        changed |= alignment_segmented(ui, &mut edited.alignment);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button_sized(
                ui,
                icons::TEXT_ITALIC,
                "Italic",
                theme::H_SM,
                edited.italic,
            )
            .clicked()
            {
                edited.italic = !edited.italic;
                changed = true;
            }
            if theme::icon_button_sized(ui, icons::TEXT_B, "Bold", theme::H_SM, edited.bold)
                .clicked()
            {
                edited.bold = !edited.bold;
                changed = true;
            }
        });
    });

    let _ = theme::disclosure(ui, "text-advanced", "Advanced", false, |ui| {
        ui.label(theme::small_text("Timing"));
        changed |= timecode_range_editor(
            ui,
            &mut edited.start_ms,
            &mut edited.end_ms,
            project_duration,
            "text-range",
        );
        ui.add_space(theme::S1);
        ui.label(theme::small_text("Position"));
        changed |= fraction_row(ui, "Horizontal", &mut edited.x);
        changed |= fraction_row(ui, "Vertical", &mut edited.y);
        changed |= fraction_row(ui, "Opacity", &mut edited.opacity);

        ui.add_space(theme::S1);
        ui.label(theme::small_text("Outline"));
        changed |= value_slider_row(ui, "Width", &mut edited.outline_width, 0.0, 12.0, 1);
        changed |= color_row(ui, "Color", &mut edited.outline_color);

        ui.add_space(theme::S1);
        ui.label(theme::small_text("Shadow"));
        changed |= value_slider_row(
            ui,
            "Horizontal",
            &mut edited.shadow_offset[0],
            -0.25,
            0.25,
            2,
        );
        changed |= value_slider_row(ui, "Vertical", &mut edited.shadow_offset[1], -0.25, 0.25, 2);
        changed |= color_row(ui, "Color", &mut edited.shadow_color);

        ui.add_space(theme::S1);
        ui.label(theme::small_text("Background"));
        changed |= color_row(ui, "Color", &mut edited.background_color);
        if edited.background_color[3] > 0 {
            ui.label(theme::small_text("Grows the outline to keep text legible."));
        }
    });

    ui.add_space(theme::S2);
    if theme::ghost_button(ui, "Duplicate text").clicked()
        && let Some(project) = &mut studio.project
    {
        let mut duplicate = edited.clone();
        duplicate.id = 0;
        duplicate.x = (duplicate.x + 0.025).min(1.0);
        duplicate.y = (duplicate.y + 0.025).min(1.0);
        match project.add_text_overlay(duplicate) {
            Ok(id) => {
                studio.selected_overlay = Some(id);
                studio.save_editor_now();
                return;
            }
            Err(error) => studio.set_error(error),
        }
    }
    if theme::button_with(ui, theme::Kind::Ghost, Some(icons::TRASH), "Delete text").clicked()
        && let Some(project) = &mut studio.project
    {
        match project.remove_text_overlay(id) {
            Ok(_) => {
                studio.selected_overlay = None;
                studio.save_editor_now();
                return;
            }
            Err(error) => studio.set_error(error),
        }
    }
    if changed && let Some(project) = &mut studio.project {
        let result = project.edit_text_overlay(id, |overlay| {
            *overlay = edited;
            Ok(())
        });
        match result {
            Ok(()) => studio.save_editor_now(),
            Err(error) => studio.set_error(error),
        }
    }
}

pub(super) fn blur_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(project) = &studio.project else {
        return;
    };
    let regions = project.blur_regions.clone();
    let duration = project.duration_ms().max(1);
    let playhead = studio.playhead_ms;
    theme::section_title(ui, "Regions");
    if regions.is_empty() {
        ui.label(theme::small_text("No sensitive areas marked."));
    }
    let selected = ui.data(|data| data.get_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
    let has_regions = !regions.is_empty();
    for region in &regions {
        let active_at_playhead = region.is_active_at(playhead);
        let label = format!(
            "{} – {}{}",
            format_duration(region.start_ms),
            format_duration(region.end_ms),
            if active_at_playhead { " · active" } else { "" }
        );
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 34.0).max(80.0);
            if list_row(
                ui,
                Some(icons::DROP),
                &label,
                selected == Some(region.id),
                width,
            )
            .clicked()
            {
                ui.data_mut(|data| {
                    data.insert_temp(egui::Id::new(SELECTED_BLUR_ID), region.id);
                });
            }
            if theme::icon_button_sized(ui, icons::TRASH, "Remove this region", theme::H_SM, false)
                .clicked()
            {
                if let Some(project) = &mut studio.project {
                    let _ = project.remove_blur_region(region.id);
                    studio.save_editor_now();
                }
                ui.data_mut(|data| data.remove_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
            }
        });
    }

    if theme::secondary_button(ui, "Add blur region")
        .on_hover_text("Add a movable, resizable blur region at the playhead")
        .clicked()
    {
        let known = studio
            .project
            .as_ref()
            .and_then(|project| project.blur_regions.iter().map(|region| region.id).max())
            .unwrap_or(0);
        studio.add_blur_region();
        if let Some(id) = studio
            .project
            .as_ref()
            .and_then(|project| project.blur_regions.iter().map(|region| region.id).max())
            .filter(|id| *id > known)
        {
            ui.data_mut(|data| data.insert_temp(egui::Id::new(SELECTED_BLUR_ID), id));
        }
    }
    ui.label(theme::small_text("Drag on the video to draw a region."))
        .on_hover_text("Select a region to move it; drag a corner to resize it.");

    let Some(region) = studio
        .project
        .as_ref()
        .and_then(|project| {
            project
                .blur_regions
                .iter()
                .find(|region| Some(region.id) == selected)
        })
        .cloned()
    else {
        if has_regions {
            ui.label(theme::small_text(
                "Select a blur region to edit where and when it appears.",
            ));
        }
        return;
    };
    let mut edited = region.clone();
    let mut changed = value_slider_row(ui, "Intensity", &mut edited.strength, 1.0, 100.0, 0);
    let _ = theme::disclosure(ui, "blur-advanced", "Advanced", false, |ui| {
        ui.label(theme::small_text("Timing"));
        changed |= timecode_range_editor(
            ui,
            &mut edited.start_ms,
            &mut edited.end_ms,
            duration,
            "blur-range",
        );
        ui.add_space(theme::S1);
        ui.label(theme::small_text("Position and size"));
        changed |= value_slider_row(
            ui,
            "X",
            &mut edited.x,
            0.0,
            (1.0 - edited.width).max(0.01) as f32,
            2,
        );
        changed |= value_slider_row(
            ui,
            "Y",
            &mut edited.y,
            0.0,
            (1.0 - edited.height).max(0.01) as f32,
            2,
        );
        changed |= value_slider_row(
            ui,
            "Width",
            &mut edited.width,
            0.01,
            (1.0 - edited.x).max(0.01) as f32,
            2,
        );
        changed |= value_slider_row(
            ui,
            "Height",
            &mut edited.height,
            0.01,
            (1.0 - edited.y).max(0.01) as f32,
            2,
        );
    });
    if theme::button_with(ui, theme::Kind::Ghost, Some(icons::TRASH), "Delete region")
        .on_hover_text("Remove this blur region from the timeline")
        .clicked()
        && let Some(project) = &mut studio.project
        && project.remove_blur_region(region.id).is_ok()
    {
        studio.save_editor_now();
        ui.data_mut(|data| data.remove_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
        return;
    }
    if changed {
        edited.width = edited.width.clamp(0.01, (1.0 - edited.x).max(0.01));
        edited.height = edited.height.clamp(0.01, (1.0 - edited.y).max(0.01));
        edited.x = edited.x.clamp(0.0, (1.0 - edited.width).max(0.0));
        edited.y = edited.y.clamp(0.0, (1.0 - edited.height).max(0.0));
        if let Some(project) = &mut studio.project {
            match project.edit_blur_region(region.id, |region| {
                *region = edited;
                Ok(())
            }) {
                Ok(()) => {
                    studio.save_editor_now();
                }
                Err(error) => studio.set_error(error),
            }
        }
    }
}

pub(super) fn export_inspector(studio: &mut Studio, ui: &mut egui::Ui) {
    theme::section_title(ui, "Preset");
    egui::ComboBox::from_id_salt("default-preset")
        .selected_text(preset_label(&studio.preferences.default_preset))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            for id in [
                "original", "1440p60", "1440p30", "1080p60", "1080p30", "720p60", "720p30",
                "custom",
            ] {
                if ui
                    .selectable_label(studio.preferences.default_preset == id, preset_label(id))
                    .clicked()
                {
                    studio.preferences.default_preset = id.to_owned();
                    let _ = studio.save_preferences();
                }
            }
        });
    let _ = theme::disclosure(ui, "export-advanced", "Advanced", false, |ui| {
        if studio.preferences.default_preset != "original" {
            ui.label(
                RichText::new("Caps output shape; never upscales or duplicates frames.")
                    .font(theme::small())
                    .color(theme::WARNING),
            )
            .on_hover_text(
                "This preset caps the output shape. Upscaling and frame duplication are disabled, so a smaller or slower source keeps its native width, height, or frame rate.",
            );
        }
        ui.label(theme::small_text(
            "Each export renders frame-accurately from the edited timeline.",
        ));
    });

    let mut cancel_export = None;
    for (index, task) in studio.export_tasks.iter().enumerate() {
        ui.add_space(theme::S1);
        ui.label(
            RichText::new(task.label.clone())
                .font(theme::semibold(theme::SIZE_SMALL))
                .color(theme::TEXT),
        );
        ui.label(theme::small_text(task.progress.message.as_str()));
        if let Some(eta) = task.progress.eta_ms {
            ui.label(theme::small_text(format!(
                "About {} remaining",
                format_duration(eta)
            )));
        }
        let width = ui.available_width();
        theme::progress_bar(ui, task.progress.percent / 100.0, width);
        ui.label(theme::small_text(format!("{:.0}%", task.progress.percent)));
        if theme::ghost_button(ui, "Cancel export").clicked() {
            cancel_export = Some(index);
        }
    }
    if let Some(index) = cancel_export {
        studio.cancel_export_at(index);
    }

    ui.add_space(theme::S2);
    if theme::primary_button(ui, "Export locally").clicked() {
        studio.start_local_export();
    }
    if theme::secondary_button(ui, "Export and share").clicked() {
        studio.request_share();
    }
    if theme::ghost_button(ui, "Upload original").clicked() {
        studio.start_original_upload();
    }
}
