//! Exercise the actual UI event handler without creating a native window/GPU.
use super::*;
use crate::connection::{FbRect, VncCommand};
use std::sync::Arc;
use tokio::sync::Semaphore;

fn pixel(x: u32, rgba: [u8; 4]) -> VncEvent {
    VncEvent::FramebufferRects(vec![FbRect {
        x,
        y: 0,
        w: 1,
        h: 1,
        rgba: rgba.to_vec(),
    }])
}

fn texture_pixels(delta: &egui::TexturesDelta, id: egui::TextureId) -> Vec<Color32> {
    let mut pixels = Vec::new();
    let mut width = 0;
    for (_, change) in delta.set.iter().filter(|(texture, _)| *texture == id) {
        let egui::ImageData::Color(image) = &change.image else {
            panic!("expected color texture")
        };
        if let Some([x, y]) = change.pos {
            for row in 0..image.height() {
                let start = (y + row) * width + x;
                pixels[start..start + image.width()]
                    .copy_from_slice(&image.pixels[row * image.width()..(row + 1) * image.width()]);
            }
        } else {
            width = image.width();
            pixels = image.pixels.clone();
        }
    }
    pixels
}

#[test]
fn actual_ui_prepares_pixels_in_fifo_order_before_releasing_update_fences() {
    let ctx = egui::Context::default();
    let mut app = VncApp::from_initial(None);
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let (cmd_tx, commands) = crossbeam_channel::unbounded();
    app.connection = Some(VncConnection::from_channels(event_rx, cmd_tx));
    let credits = Arc::new(Semaphore::new(2));
    let first = credits.clone().try_acquire_owned().unwrap();
    let second = credits.clone().try_acquire_owned().unwrap();
    event_tx
        .send(VncEvent::DesktopSize(2, 1))
        .unwrap_or_else(|_| panic!("send size"));
    event_tx
        .send(pixel(0, [255, 0, 0, 255]))
        .unwrap_or_else(|_| panic!("send pixels"));
    assert_eq!(credits.available_permits(), 0);
    ctx.begin_pass(Default::default());
    app.process_events(&ctx);
    // Merely dequeuing/preparing rectangle events cannot release a fence that
    // has not arrived yet. Verify the actual ColorImage/set_partial output.
    assert_eq!(credits.available_permits(), 0);
    let old_texture = app.texture.as_ref().unwrap().id();
    let output = ctx.end_pass();
    assert_eq!(
        texture_pixels(&output.textures_delta, old_texture),
        [Color32::RED, Color32::BLACK]
    );

    event_tx
        .send(VncEvent::UpdateComplete(first))
        .unwrap_or_else(|_| panic!("send first fence"));
    event_tx
        .send(VncEvent::DesktopSize(3, 1))
        .unwrap_or_else(|_| panic!("send resize"));
    event_tx
        .send(pixel(1, [0, 0, 255, 255]))
        .unwrap_or_else(|_| panic!("send later pixels"));
    event_tx
        .send(VncEvent::UpdateComplete(second))
        .unwrap_or_else(|_| panic!("send second fence"));
    event_tx
        .send(VncEvent::ClipboardStatus {
            message: "control after pixels".into(),
            is_error: false,
        })
        .unwrap_or_else(|_| panic!("send control"));
    assert_eq!(credits.available_permits(), 0);
    ctx.begin_pass(Default::default());
    app.process_events(&ctx);
    assert_eq!(credits.available_permits(), 2);
    assert_eq!((app.fb_width, app.fb_height), (3, 1));
    assert_eq!(app.status_msg, "control after pixels");
    let new_texture = app.texture.as_ref().unwrap().id();
    let output = ctx.end_pass();
    assert_ne!(old_texture, new_texture);
    assert!(output.textures_delta.free.contains(&old_texture));
    assert_eq!(
        texture_pixels(&output.textures_delta, new_texture),
        [Color32::BLACK, Color32::BLUE, Color32::BLACK]
    );

    // Empty/resize-only completion and terminal events do not leak credits.
    let last = credits.clone().try_acquire_owned().unwrap();
    event_tx
        .send(VncEvent::UpdateComplete(last))
        .unwrap_or_else(|_| panic!("send final fence"));
    event_tx
        .send(VncEvent::Disconnected)
        .unwrap_or_else(|_| panic!("send disconnect"));
    app.process_events(&ctx);
    assert_eq!(credits.available_permits(), 2);
    assert!(app.connection.is_none() && app.texture.is_none());
    assert!(matches!(commands.try_recv(), Ok(VncCommand::Disconnect)));
}

#[test]
fn actual_ui_retains_fences_for_the_entire_collected_snapshot() {
    let ctx = egui::Context::default();
    // Consume egui's initial/font repaint passes before installing the probe;
    // otherwise a zero-delay repaint is already pending and is coalesced.
    for _ in 0..2 {
        ctx.begin_pass(Default::default());
        drop(ctx.end_pass());
    }
    let mut app = VncApp::from_initial(None);
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let (cmd_tx, _commands) = crossbeam_channel::unbounded();
    app.connection = Some(VncConnection::from_channels(event_rx, cmd_tx));
    let credits = Arc::new(Semaphore::new(2));
    let first = credits.clone().try_acquire_owned().unwrap();
    let second = credits.clone().try_acquire_owned().unwrap();
    for event in [
        VncEvent::DesktopSize(2, 1),
        pixel(0, [255, 0, 0, 255]),
        VncEvent::UpdateComplete(first),
        pixel(1, [0, 255, 0, 255]),
        VncEvent::UpdateComplete(second),
    ] {
        event_tx
            .send(event)
            .unwrap_or_else(|_| panic!("send update batch"));
    }
    assert_eq!(credits.available_permits(), 0);
    // A repaint is requested by the real rectangle handler before its fence.
    // No credit may be released at collection time, before that preparation.
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed_callback = observed.clone();
    let credits_callback = credits.clone();
    ctx.set_request_repaint_callback(move |_| {
        if !observed_callback.swap(true, std::sync::atomic::Ordering::SeqCst) {
            assert_eq!(
                credits_callback.available_permits(),
                0,
                "fences released while collecting events"
            );
        }
    });
    ctx.begin_pass(Default::default());
    // Clear any begin-pass repaint notification before exercising the handler.
    observed.store(false, std::sync::atomic::Ordering::SeqCst);
    app.process_events(&ctx);
    assert!(
        observed.load(std::sync::atomic::Ordering::SeqCst),
        "repaint observation did not run"
    );
    assert_eq!(credits.available_permits(), 2);
    let texture = app.texture.as_ref().unwrap().id();
    let output = ctx.end_pass();
    assert_eq!(
        texture_pixels(&output.textures_delta, texture),
        [Color32::RED, Color32::GREEN]
    );
}

#[test]
fn profiling_metadata_does_not_release_credits_or_change_texture_pixels() {
    use crate::profiling::UpdateProfile;
    use std::time::{Duration, Instant};
    let ctx = egui::Context::default();
    let mut app = VncApp::with_sessions(None, Vec::new());
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let (cmd_tx, _commands) = crossbeam_channel::unbounded();
    app.connection = Some(VncConnection::from_channels(event_rx, cmd_tx));
    let credits = Arc::new(Semaphore::new(2));
    let permit = credits.clone().try_acquire_owned().unwrap();
    event_tx.send(VncEvent::DesktopSize(1, 1)).unwrap();
    event_tx
        .send(VncEvent::ProfileUpdate(UpdateProfile {
            sequence: 1,
            started: Instant::now(),
            queued: Instant::now(),
            receive: Duration::ZERO,
            decode_apply: Duration::ZERO,
            framebuffer: Duration::ZERO,
            framebuffer_complete: true,
            snapshot: Duration::ZERO,
            credit_wait: Duration::ZERO,
            payload_bytes: 4,
        }))
        .unwrap();
    ctx.begin_pass(Default::default());
    app.process_events(&ctx);
    drop(ctx.end_pass());
    assert_eq!(credits.available_permits(), 1);
    event_tx.send(pixel(0, [255, 0, 0, 255])).unwrap();
    event_tx.send(VncEvent::UpdateComplete(permit)).unwrap();
    ctx.begin_pass(Default::default());
    app.process_events(&ctx);
    let out = ctx.end_pass();
    let image = &out.textures_delta.set.last().unwrap().1.image;
    let egui::ImageData::Color(image) = image else {
        panic!("color expected")
    };
    assert_eq!(image.pixels, [Color32::RED]);
    assert_eq!(credits.available_permits(), 2);
    assert!(app.profile.active.is_none());
}

#[test]
fn diagnostic_app_does_not_remember_fixture_sessions() {
    let mut app = VncApp::with_sessions(None, Vec::new());
    app.persist_sessions = false;
    app.current_host = "127.0.0.1".into();
    app.current_port = 5900;
    app.desktop_name = "synthetic fixture".into();
    app.remember_session();
    assert!(app.sessions.is_empty());
}

fn session_editor(count: usize, editing: usize) -> VncApp {
    let saved = (0..count)
        .map(|i| Session {
            id: format!("fixture-id-{i}"),
            name: format!("Session {i}"),
            host: format!("desktop-{i}.invalid"),
            port: 5900 + i as u16,
            username: Some(format!("vnc-user-{i}")),
            password: format!("dummy-password-{i}"),
            ssh_user: format!("ssh-user-{i}"),
        })
        .collect();
    let mut app = VncApp::with_sessions(None, saved);
    app.persist_sessions = false;
    let s = &app.sessions[editing];
    app.sf_name = s.name.clone();
    app.sf_host = s.host.clone();
    app.sf_port = s.port.to_string();
    app.sf_username = s.username.clone().unwrap();
    app.sf_password = s.password.clone();
    app.session_selected = Some(editing);
    app.sf_editing = Some(editing);
    app
}

#[test]
fn removing_an_earlier_session_keeps_edits_on_the_same_account() {
    let mut app = session_editor(3, 1);
    let mut edited = app.sessions[1].clone();
    let other = app.sessions[2].clone();
    app.sf_name = "Updated session".into();
    app.sf_password = "updated dummy password".into();
    edited.name = app.sf_name.clone();
    edited.password = app.sf_password.clone();
    app.remove_session(0);
    app.apply_session_form();
    assert_eq!(app.sessions, [edited, other]);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
}

#[test]
fn removing_an_earlier_session_keeps_the_last_session_editable() {
    let mut app = session_editor(2, 1);
    let mut expected = app.sessions[1].clone();
    app.sf_name = "Still editable".into();
    expected.name = app.sf_name.clone();
    app.remove_session(0);
    app.apply_session_form();
    assert_eq!(app.sessions, [expected]);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
}

#[test]
fn removing_a_later_session_keeps_the_current_editor() {
    let mut app = session_editor(3, 0);
    let other = app.sessions[1].clone();
    let mut edited = app.sessions[0].clone();
    app.sf_name = "Updated first".into();
    edited.name = app.sf_name.clone();
    app.remove_session(2);
    app.apply_session_form();
    assert_eq!(app.sessions, [edited, other]);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
}

#[test]
fn removing_the_edited_session_does_not_overwrite_its_neighbor() {
    let mut app = session_editor(3, 1);
    let first = app.sessions[0].clone();
    let last = app.sessions[2].clone();
    let removed_id = app.sessions[1].id.clone();
    app.remove_session(1);
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
    // Existing behavior retains the form as a new, independently identified
    // session. Saving it must not replace either surviving account.
    app.apply_session_form();
    assert_eq!(app.sessions.len(), 3);
    assert_eq!(app.sessions[0], first);
    assert_eq!(app.sessions[1], last);
    assert_ne!(app.sessions[2].id, removed_id);
    assert!(app.sessions[2].ssh_user.is_empty());
}

#[test]
fn removing_sessions_adjusts_selection_and_editor_independently() {
    for selected in 0..3 {
        for editing in 0..3 {
            for removed in 0..3 {
                let mut app = session_editor(3, editing);
                app.session_selected = Some(selected);
                let selected_id = app.sessions[selected].id.clone();
                let editing_id = app.sessions[editing].id.clone();
                app.remove_session(removed);
                let locate = |id: &str| app.sessions.iter().position(|s| s.id == id);
                assert_eq!(app.session_selected, locate(&selected_id));
                assert_eq!(app.sf_editing, locate(&editing_id));
            }
        }
    }
}

#[test]
fn repeated_removals_preserve_the_new_session_form() {
    let mut app = session_editor(3, 2);
    app.session_selected = None;
    app.sf_editing = None;
    app.sf_name = "New draft".into();
    for index in [1, 0, 0] {
        app.remove_session(index);
        assert_eq!(app.session_selected, None);
        assert_eq!(app.sf_editing, None);
        assert_eq!(app.sf_name, "New draft");
    }
    app.apply_session_form();
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.sessions[0].name, "New draft");
}

#[test]
fn pending_session_connections_follow_the_remaining_account() {
    assert_eq!(VncApp::session_index_after_removal(None, 1), None);
    assert_eq!(VncApp::session_index_after_removal(Some(0), 1), Some(0));
    assert_eq!(VncApp::session_index_after_removal(Some(1), 1), None);
    assert_eq!(VncApp::session_index_after_removal(Some(2), 1), Some(1));
    assert_eq!(VncApp::session_index_after_removal(Some(0), 0), None);
    assert_eq!(VncApp::session_index_after_removal(Some(1), 0), Some(0));
}

#[test]
fn reloading_sessions_keeps_edits_on_the_same_account_after_reordering() {
    let mut app = session_editor(3, 1);
    let first = app.sessions[0].clone();
    let last = app.sessions[2].clone();
    let mut edited = app.sessions[1].clone();
    app.sf_name = "Unsaved label".into();
    app.sf_password = "unsaved dummy password".into();
    edited.name = app.sf_name.clone();
    edited.password = app.sf_password.clone();
    app.replace_sessions(vec![app.sessions[1].clone(), first.clone(), last.clone()]);
    app.apply_session_form();
    assert_eq!(app.sessions, [edited, first, last]);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
}

#[test]
fn reloading_after_external_deletion_keeps_the_last_session_editable() {
    let mut app = session_editor(2, 1);
    let mut expected = app.sessions[1].clone();
    app.sf_name = "Still editable after reload".into();
    expected.name = app.sf_name.clone();
    app.replace_sessions(vec![app.sessions[1].clone()]);
    app.apply_session_form();
    assert_eq!(app.sessions, [expected]);
}

#[test]
fn reloading_without_the_edited_session_preserves_an_invalidated_draft() {
    let mut app = session_editor(3, 1);
    let remaining = vec![app.sessions[0].clone(), app.sessions[2].clone()];
    app.replace_sessions(remaining.clone());
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
    assert!(app.sf_edit_invalidated);
    assert!(!app.apply_session_form());
    assert_eq!(app.sessions, remaining);
    assert_eq!(app.sf_name, "Session 1");

    app.reset_session_form();
    app.sf_host = "intended-new-host.invalid".into();
    assert!(app.apply_session_form());
    assert_eq!(app.sessions[2].host, "intended-new-host.invalid");
    assert!(app.sessions[2].ssh_user.is_empty());
}

#[test]
fn reloading_sessions_remaps_selection_and_editor_independently() {
    for selected in 0..3 {
        for editing in 0..3 {
            let mut app = session_editor(3, editing);
            app.session_selected = Some(selected);
            let selected_id = app.sessions[selected].id.clone();
            let editing_id = app.sessions[editing].id.clone();
            let mut reloaded = app.sessions.clone();
            reloaded.rotate_left(1);
            app.replace_sessions(reloaded);
            let locate = |id: &str| app.sessions.iter().position(|s| s.id == id);
            assert_eq!(app.session_selected, locate(&selected_id));
            assert_eq!(app.sf_editing, locate(&editing_id));
        }
    }
}

#[test]
fn reloading_sessions_uses_unique_ids_and_preserves_unsaved_form_values() {
    let mut app = session_editor(3, 1);
    let mut reloaded = app.sessions.clone();
    reloaded.rotate_left(1);
    reloaded[0].name = "Externally renamed".into();
    reloaded[0].ssh_user = "updated ssh user".into();
    app.sf_name = "Unsaved label".into();
    app.replace_sessions(reloaded);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
    assert_eq!(app.sf_name, "Unsaved label");
    app.apply_session_form();
    assert_eq!(app.sessions[0].ssh_user, "updated ssh user");
}

#[test]
fn reloading_legacy_sessions_requires_one_exact_match() {
    let mut app = session_editor(3, 1);
    for session in &mut app.sessions {
        session.id.clear();
    }
    let mut reloaded = app.sessions.clone();
    reloaded.rotate_left(1);
    app.replace_sessions(reloaded);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
    let mut changed = app.sessions.clone();
    changed[0].username = Some("different account".into());
    app.replace_sessions(changed);
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
}

#[test]
fn deleting_one_of_two_identical_rows_elsewhere_does_not_attach_to_the_sibling() {
    for legacy in [false, true] {
        let mut app = session_editor(2, 0);
        if legacy {
            app.sessions[0].id.clear();
        }
        let twin = app.sessions[0].clone();
        app.sessions[1] = twin.clone();
        app.session_selected = Some(0);
        app.sf_editing = Some(0);
        app.sf_name = "Unsaved edit of the deleted row".into();
        // Another window deleted row 0; only its identical sibling remains.
        app.replace_sessions(vec![twin.clone()]);
        assert_eq!(app.session_selected, None, "legacy={legacy}");
        assert_eq!(app.sf_editing, None, "legacy={legacy}");
        app.apply_session_form();
        assert_eq!(app.sessions[0], twin, "legacy={legacy}");
    }
}

#[test]
fn reloading_ambiguous_or_missing_sessions_does_not_select_a_neighbor() {
    for legacy in [false, true] {
        let mut app = session_editor(3, 1);
        if legacy {
            app.sessions[1].id.clear();
        }
        let mut ambiguous = app.sessions.clone();
        ambiguous.push(app.sessions[1].clone());
        app.replace_sessions(ambiguous);
        assert_eq!(app.session_selected, None);
        assert_eq!(app.sf_editing, None);
    }
    let mut app = session_editor(3, 1);
    app.session_selected = Some(100);
    app.sf_editing = None;
    app.sf_name = "New draft".into();
    app.replace_sessions(app.sessions.clone());
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
    assert_eq!(app.sf_name, "New draft");
    app.replace_sessions(Vec::new());
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
    assert_eq!(app.sf_name, "New draft");
}

fn share_id(app: &mut VncApp) {
    for session in &mut app.sessions {
        session.id = "shared-id".into();
    }
}

#[test]
fn saving_a_duplicate_id_does_not_overwrite_the_other_session() {
    let mut app = session_editor(2, 1);
    share_id(&mut app);
    let first = app.sessions[0].clone();
    let second_host = app.sessions[1].host.clone();
    app.sf_name = "Edited second".into();
    app.sf_password = "edited-secret".into();
    app.apply_session_form();
    assert_eq!(app.sessions.len(), 2);
    assert_eq!(app.sessions[0], first);
    assert_eq!(app.sessions[1].name, "Edited second");
    assert_eq!(app.sessions[1].password, "edited-secret");
    assert_eq!(app.sessions[1].host, second_host);
    assert_ne!(app.sessions[1].id, first.id);
    assert!(!app.sessions[1].id.is_empty());
}

#[test]
fn reloading_a_shared_id_does_not_overwrite_the_surviving_session() {
    let mut app = session_editor(2, 1);
    share_id(&mut app);
    let survivor = app.sessions[0].clone();
    app.sf_name = "Edited duplicate".into();
    app.sf_password = "edited-secret".into();
    app.replace_sessions(vec![survivor.clone()]);
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sf_editing, None);
    assert!(!app.apply_session_form());
    assert_eq!(app.sessions[0], survivor);
    assert_ne!(app.sessions[0].name, "Edited duplicate");
    assert_ne!(app.sessions[0].password, "edited-secret");
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.sf_name, "Edited duplicate");
    assert_eq!(app.sf_password, "edited-secret");
}

#[test]
fn reloading_duplicate_ids_keeps_the_editor_on_the_matching_instance() {
    let mut app = session_editor(2, 1);
    share_id(&mut app);
    let first = app.sessions[0].clone();
    let second = app.sessions[1].clone();
    app.sf_name = "Edited second".into();
    app.replace_sessions(vec![first.clone(), second.clone()]);
    assert_eq!(app.session_selected, Some(1));
    assert_eq!(app.sf_editing, Some(1));
    app.apply_session_form();
    assert_eq!(app.sessions.len(), 2);
    assert_eq!(app.sessions[0], first);
    assert_eq!(app.sessions[1].name, "Edited second");
    assert_eq!(app.sessions[1].host, second.host);
    assert_eq!(app.sessions[1].password, second.password);
    assert_ne!(app.sessions[0].id, app.sessions[1].id);
}

#[test]
fn removing_one_shared_id_keeps_the_other_instance() {
    let mut app = session_editor(2, 1);
    share_id(&mut app);
    let survivor = app.sessions[1].clone();
    app.remove_session(0);
    assert_eq!(app.sessions, vec![survivor.clone()]);
    assert_eq!(app.session_selected, Some(0));
    assert_eq!(app.sf_editing, Some(0));
    app.sf_name = "Still the survivor".into();
    app.apply_session_form();
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.sessions[0].name, "Still the survivor");
    assert_eq!(app.sessions[0].host, survivor.host);
    assert_eq!(app.sessions[0].password, survivor.password);
    assert_eq!(app.sessions[0].ssh_user, survivor.ssh_user);
    assert_eq!(app.sessions[0].id, survivor.id);
}

#[test]
fn label_only_save_reloads_a_rotated_password() {
    let mut app = session_editor(2, 1);
    let baseline = app.sessions[1].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_name = "Renamed".into();
    let mut disk = app.sessions.clone();
    disk[1].password = "rotated-password".into();
    let mut written = None;
    assert!(app.save_with_reload(Some(Ok(disk)), |sessions| {
        written = Some(sessions.to_vec());
        Ok(())
    }));
    let written = written.expect("save writes the reloaded row");
    let row = written
        .iter()
        .find(|session| session.id == baseline.id)
        .expect("edited row");
    assert_eq!(row.name, "Renamed");
    assert_eq!(row.password, "rotated-password");
    assert_eq!(app.sf_name, "Renamed");
}

#[test]
fn save_retries_cannot_recreate_an_externally_deleted_session() {
    let mut app = session_editor(2, 1);
    let kept = app.sessions[0].clone();
    app.sf_baseline = Some(app.sessions[1].clone());
    app.sf_name = "Unsaved edit".into();
    for _ in 0..2 {
        assert!(!app.save_with_reload(Some(Ok(vec![kept.clone()])), |_| {
            panic!("the stale edit must not write, including on retry")
        }));
    }
    assert_eq!(app.sessions, vec![kept.clone()]);
    assert_eq!(app.sf_name, "Unsaved edit");
    assert!(app.status_msg.contains("changed"));

    app.finish_session_window(None, Some(0), None, None, |_| {
        panic!("selecting a row must not write")
    });
    app.sf_name = "Deliberate edit".into();
    assert!(app.save_with_reload(Some(Ok(vec![kept.clone()])), |rows| {
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, kept.id);
        assert_eq!(rows[0].name, "Deliberate edit");
        Ok(())
    }));
}

#[test]
fn failed_reload_before_save_keeps_the_draft() {
    let mut app = session_editor(1, 0);
    app.sf_baseline = Some(app.sessions[0].clone());
    app.sf_name = "Renamed".into();
    let before = app.sessions.clone();
    assert!(
        !app.save_with_reload(Some(Err("malformed JSON".into())), |_| {
            panic!("writer must not run")
        })
    );
    assert_eq!(app.sessions, before);
    assert_eq!(app.sf_name, "Renamed");
    assert!(!app.sessions_writable());
}

#[test]
fn reload_cancels_a_queued_delete() {
    let mut app = session_editor(2, 0);
    let kept = app.sessions[1].clone();
    let mut written = None;
    app.finish_session_window(
        Some(Ok(vec![kept.clone()])),
        None,
        Some(0),
        None,
        |sessions| {
            written = Some(sessions.to_vec());
            Ok(())
        },
    );
    assert!(written.is_none());
    assert_eq!(app.sessions, vec![kept]);
}

#[test]
fn queued_delete_writes_the_staged_list() {
    let mut app = session_editor(2, 0);
    let kept = app.sessions[1].clone();
    let mut written = None;
    app.finish_session_window(None, None, Some(0), None, |sessions| {
        written = Some(sessions.to_vec());
        Ok(())
    });
    let written = written.expect("delete writes the staged list");
    assert_eq!(written, vec![kept.clone()]);
    assert_eq!(app.sessions, vec![kept]);
}

#[test]
fn label_only_save_keeps_a_password_changed_on_reload() {
    let mut app = session_editor(2, 1);
    let baseline = app.sessions[1].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_name = "Renamed".into();
    let mut updated = baseline.clone();
    updated.password = "remote-password".into();
    app.replace_sessions(vec![updated]);
    assert_eq!(app.sf_editing, Some(0));
    app.apply_session_form();
    assert_eq!(app.sessions[0].name, "Renamed");
    assert_eq!(app.sessions[0].password, "remote-password");
    assert_eq!(app.sessions[0].id, baseline.id);
    assert!(!app.status_msg.starts_with("Error"));
}

#[test]
fn conflicting_password_edit_does_not_save_or_connect() {
    let mut app = session_editor(2, 1);
    let baseline = app.sessions[1].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_name = "Renamed".into();
    app.sf_password = "local-password".into();
    let mut updated = baseline.clone();
    updated.password = "remote-password".into();
    app.replace_sessions(vec![updated]);
    assert!(app
        .save_and_connect_index(|_| panic!("writer must not run"))
        .is_none());
    assert_eq!(app.sessions[0].name, baseline.name);
    assert_eq!(app.sessions[0].password, "remote-password");
    assert!(app.status_msg.starts_with("Error"));
    assert_eq!(app.sf_name, "Renamed");
    assert_eq!(app.sf_password, "local-password");
}

#[test]
fn auth_credentials_are_not_sent_to_the_edited_host() {
    let mut app = session_editor(1, 0);
    let mut baseline = app.sessions[0].clone();
    baseline.username = None;
    baseline.password.clear();
    app.sessions[0] = baseline.clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_username.clear();
    app.sf_password.clear();
    app.sf_host = "host-b.example".into();
    app.sf_password = "password-b".into();
    app.sessions[0].username = Some("alice".into());
    app.sessions[0].password = "password-a".into();
    assert!(app
        .save_and_connect_index(|_| panic!("writer must not run"))
        .is_none());
    assert_eq!(app.sessions[0].host, baseline.host);
    assert_eq!(app.sessions[0].username.as_deref(), Some("alice"));
    assert_eq!(app.sessions[0].password, "password-a");
    assert_eq!(app.sf_host, "host-b.example");
    assert_eq!(app.sf_password, "password-b");
    assert!(app.status_msg.contains("password"));
    assert!(app.status_msg.contains("connection"));
}

#[test]
fn failed_session_reload_keeps_the_list_and_editor() {
    let mut app = session_editor(2, 1);
    app.sf_name = "Unsaved label".into();
    app.sf_baseline = Some(app.sessions[1].clone());
    let saved = app.sessions.clone();
    assert!(!app.reload_sessions_from(Err("sessions file is unreadable".into())));
    assert_eq!(app.sessions, saved);
    assert_eq!(app.sf_editing, Some(1));
    assert_eq!(app.sf_name, "Unsaved label");
    assert!(app.sf_baseline.is_some());
    assert_eq!(
        app.session_load_error.as_deref(),
        Some("sessions file is unreadable")
    );
    assert!(!app.sessions_writable());
    assert!(app.reload_sessions_from(Ok(Vec::new())));
    assert!(app.sessions.is_empty());
    assert_eq!(app.sf_editing, None);
    assert!(app.sf_baseline.is_none());
    assert!(app.sessions_writable());
}

#[test]
fn failed_reload_blocks_save_delete_and_ssh_user_updates() {
    let mut app = session_editor(2, 0);
    let before = app.sessions.clone();
    app.current_host = before[0].host.clone();
    assert!(!app.reload_sessions_from(Err("malformed JSON".into())));
    assert!(!app.sessions_writable());
    assert!(app
        .save_and_connect_index(|_| panic!("writer must not run"))
        .is_none());
    assert!(!app.delete_saved_session(0));
    assert!(!app.store_ssh_user("other-ssh".into()));
    assert_eq!(app.sessions, before);
    assert!(app.status_msg.contains("Reload"));
}

#[test]
fn failed_ssh_user_save_does_not_skip_an_identical_retry() {
    let mut app = session_editor(2, 0);
    let before = app.sessions.clone();
    app.current_host = before[0].host.clone();
    let user = "new-ssh-user".to_string();
    let mut expected = before.clone();
    expected[0].ssh_user = user.clone();
    assert!(!app.store_ssh_user_with(user.clone(), |staged| {
        assert_eq!(staged, expected.as_slice());
        Err("disk full".into())
    }));
    assert_eq!(app.sessions, before);
    assert!(app.status_msg.contains("disk full"));

    let mut written = None;
    assert!(app.store_ssh_user_with(user.clone(), |staged| {
        written = Some(staged.to_vec());
        Ok(())
    }));
    assert_eq!(written.as_deref(), Some(expected.as_slice()));
    assert_eq!(app.sessions, expected);
    assert!(app.store_ssh_user_with(user, |_| panic!("unchanged row")));
}

#[test]
fn failed_delete_keeps_the_row_and_queued_index() {
    let mut app = session_editor(2, 1);
    let before = app.sessions.clone();
    app.session_selected = Some(1);
    app.sf_editing = Some(1);
    assert!(!app.delete_saved_session_with(0, |_| Err("disk full".into())));
    assert_eq!(app.sessions, before);
    assert_eq!(app.session_selected, Some(1));
    assert_eq!(app.sf_editing, Some(1));
    assert_eq!(app.sessions[0].name, before[0].name);
    assert!(app.status_msg.starts_with("Error"));
}

#[test]
fn failed_rename_keeps_the_draft_until_the_write_succeeds() {
    let mut app = session_editor(1, 0);
    let baseline = app.sessions[0].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_name = "Renamed".into();
    assert!(app
        .save_and_connect_index(|_| Err("sessions file is unreadable".into()))
        .is_none());
    assert_eq!(app.sessions[0].name, baseline.name);
    assert_eq!(app.sf_name, "Renamed");
    assert_eq!(
        app.sf_baseline
            .as_ref()
            .map(|session| session.name.as_str()),
        Some(baseline.name.as_str())
    );
    assert!(app.status_msg.starts_with("Error"));

    let reloaded = app.sessions.clone();
    app.replace_sessions(reloaded);
    assert!(app.save_sessions_with(|_| Ok(())));
    assert_eq!(app.sessions[0].name, "Renamed");
    assert_eq!(
        app.sf_baseline
            .as_ref()
            .map(|session| session.name.as_str()),
        Some("Renamed")
    );
}

#[test]
fn session_load_warning_is_visible_during_a_connection_until_reload_succeeds() {
    let ctx = egui::Context::default();
    let mut app = VncApp::from_loaded(None, Err("session fixture is unreadable".into()));
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let (cmd_tx, _commands) = crossbeam_channel::unbounded();
    app.connection = Some(VncConnection::from_channels(event_rx, cmd_tx));
    event_tx
        .send(VncEvent::ClipboardStatus {
            message: "Active connection status".into(),
            is_error: false,
        })
        .unwrap_or_else(|_| panic!("send status"));
    app.process_events(&ctx);
    assert_eq!(app.status_msg, "Active connection status");
    let warning_visible = |app: &mut VncApp| {
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.render_session_load_warning(ui);
            });
        });
        output.shapes.iter().any(|shape| {
            matches!(&shape.shape, egui::epaint::Shape::Text(text)
                if text.galley.job.text.contains("session fixture is unreadable"))
        })
    };
    assert!(warning_visible(&mut app));
    assert!(app.reload_sessions_from(Ok(Vec::new())));
    assert!(!warning_visible(&mut app));
    assert_eq!(app.status_msg, "Active connection status");
}

#[test]
fn missing_session_list_cannot_replace_saved_rows() {
    let mut app = VncApp::from_loaded(None, Err("sessions file is unreadable".into()));
    assert!(app.sessions.is_empty());
    assert_eq!(
        app.session_load_error.as_deref(),
        Some("sessions file is unreadable")
    );
    app.sf_name = "Draft".into();
    app.sf_host = "desktop.example".into();
    app.sf_password = "secret".into();
    assert!(app
        .save_and_connect_index(|_| panic!("writer must not run"))
        .is_none());
    assert!(app.sessions.is_empty());
    assert_eq!(app.sf_name, "Draft");
    assert!(app.status_msg.contains("Reload"));
    assert!(!app.save_with_reader(
        || panic!("reader must not touch the session store"),
        |_| panic!("writer must not touch the session store"),
    ));

    let mut existing = app.sessions.clone();
    existing.push(Session {
        id: "loaded-id".into(),
        name: "Kept".into(),
        host: "desktop.example".into(),
        port: 5900,
        username: None,
        password: "kept-secret".into(),
        ssh_user: String::new(),
    });
    assert!(app.reload_sessions_from(Ok(existing)));
    assert_eq!(app.sessions[0].name, "Kept");
    assert!(app.sessions_writable());
    assert_eq!(app.sf_name, "Draft");
}

#[test]
fn unique_id_remap_does_not_follow_a_different_account() {
    let mut app = session_editor(2, 0);
    let mut sibling = app.sessions[1].clone();
    sibling.id = app.sessions[0].id.clone();
    sibling.host = "other.invalid".into();
    app.replace_sessions(vec![sibling.clone()]);
    assert_eq!(app.sf_editing, None);
    assert_eq!(app.session_selected, None);
    assert_eq!(app.sessions[0].host, sibling.host);
}

#[test]
fn host_edit_does_not_take_a_reloaded_password() {
    let mut app = session_editor(1, 0);
    let baseline = app.sessions[0].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_host = "other.example".into();
    let mut updated = baseline.clone();
    updated.password = "rotated-password".into();
    app.replace_sessions(vec![updated]);
    assert!(!app.apply_session_form());
    assert_eq!(app.sessions[0].host, baseline.host);
    assert_eq!(app.sessions[0].password, "rotated-password");
    assert!(app.status_msg.starts_with("Error"));
    assert!(app.status_msg.contains("password"));
    assert_eq!(app.sf_host, "other.example");
    assert_eq!(app.sf_password, baseline.password);
}

#[test]
fn password_edit_does_not_follow_a_reloaded_host() {
    let app = session_editor(1, 0);
    let baseline = app.sessions[0].clone();
    let mut form = baseline.clone();
    form.password = "local-password".into();
    let mut current = baseline.clone();
    current.host = "other.example".into();
    let error = merge_session_edit(&baseline, &form, &current).unwrap_err();
    assert!(error.contains("password"));
    assert!(error.contains("connection"));
}

#[test]
fn host_and_password_edit_stays_one_credential_set() {
    let mut app = session_editor(1, 0);
    let baseline = app.sessions[0].clone();
    app.sf_baseline = Some(baseline.clone());
    app.sf_host = "other.example".into();
    app.sf_password = "chosen-password".into();
    assert!(app.apply_session_form());
    assert_eq!(app.sessions[0].host, "other.example");
    assert_eq!(app.sessions[0].password, "chosen-password");
    assert_eq!(app.sessions[0].username, baseline.username);
}

#[test]
fn ambiguous_session_name_is_reported() {
    let mut app = session_editor(2, 0);
    app.sessions[0].id.clear();
    app.sessions[1].id.clear();
    app.sessions[1].name = app.sessions[0].name.clone();
    app.sessions[1].host = "other.invalid".into();
    app.connect_saved_session(0);
    assert!(app.status_msg.contains("distinct name"));
}
