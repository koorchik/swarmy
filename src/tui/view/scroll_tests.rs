//! A list longer than its panel follows the keyboard: whatever is selected is on screen. LIMITS ·
//! SEATS once drew its rows from the top always, so ↓ went on into seats nobody saw.

use std::path::PathBuf;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

use super::*;
use crate::claude::seats::Seat;
use crate::core::harness::Harness;
use crate::tui::app::{LimitsRow, Tab, Tone};
use crate::tui::theme::Theme;

/// The layouts people run: wall (4K and the smallest), column (and the smallest), tabs.
const SIZES: [(u16, u16); 6] = [
    (326, 81),
    (180, 45),
    (160, 81),
    (110, 40),
    (140, 34),
    (80, 24),
];

fn new_app(seats: Vec<Seat>, dir: &tempfile::TempDir) -> App {
    let mut app = App::new(Theme::named(None), false, true, seats, dir.path().into());
    app.boot = None;
    app.vault.loaded = true;
    app
}

/// 20 Claude Code seats, 12 saved logins, 6 Codex seats: two sections, 38 rows.
fn many_seats(dir: &tempfile::TempDir) -> App {
    let home = PathBuf::from("/home/alice");
    let claude = (0..20).map(|i| {
        let d = home.join(format!(".claude-{i:02}"));
        Seat::new(
            format!("seat-{i:02}"),
            d.clone(),
            d.join(".claude.json"),
            false,
        )
    });
    let codex = (0..6).map(|i| Seat::codex(format!("cdx-{i:02}"), home.join(format!(".cdx-{i}"))));
    let mut app = new_app(claude.chain(codex).collect(), dir);
    app.vault.logins = (0..12)
        .map(|i| {
            let id = format!("login-{i:02}");
            serde_json::from_value(serde_json::json!({
                "id": id, "label": id, "harness": Harness::Claude, "account_uuid": null,
                "email": null, "plan": null,
                "meta": {"fingerprint": id, "subscription_type": null, "rate_limit_tier": null,
                         "access_expires_at": null, "refresh_expires_at": null, "scopes": []},
                "oauth_account": null, "captured_at": "2026-11-01T00:00:00Z",
                "updated_at": "2026-11-01T00:00:00Z", "mounted": []
            }))
            .unwrap()
        })
        .collect();
    app
}

fn show(app: &mut App, (w, h): (u16, u16)) -> Buffer {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
    term.draw(|f| draw(f, app)).unwrap();
    term.backend().buffer().clone()
}

fn press(app: &mut App, code: KeyCode) {
    app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn text(buf: &Buffer, r: Rect) -> String {
    (r.top()..r.bottom())
        .map(|y| row_text(buf, r, y) + "\n")
        .collect()
}

fn row_text(buf: &Buffer, r: Rect, y: u16) -> String {
    (r.left()..r.right())
        .map(|x| buf[(x, y)].symbol())
        .collect()
}

/// The rows of `r` drawn as selected.
fn selected(app: &App, buf: &Buffer, r: Rect) -> Vec<String> {
    (r.top()..r.bottom())
        .filter(|y| (r.left()..r.right()).any(|x| buf[(x, *y)].bg == app.theme.sel))
        .map(|y| row_text(buf, r, y))
        .collect()
}

fn rect_of(app: &App, p: Panel) -> Rect {
    app.rects.iter().find(|x| x.0 == p).expect("drawn").1
}

/// Draws the screen and returns the one selected row of `p`.
fn selected_in(app: &mut App, p: Panel, size: (u16, u16), what: &str) -> String {
    let buf = show(app, size);
    let r = rect_of(app, p);
    let rows = selected(app, &buf, r);
    assert_eq!(rows.len(), 1, "{size:?} {what}:\n{}", text(&buf, r));
    rows[0].clone()
}

#[test]
fn limits_seats_follows_the_selection() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = many_seats(&t);
        app.focus = Panel::Limits;
        let names: Vec<String> = app
            .limits_rows()
            .into_iter()
            .map(|r| match r {
                LimitsRow::Seat(s) | LimitsRow::Login(s) => s,
            })
            .collect();
        assert_eq!(names.len(), 38);
        let down = names.iter().map(|n| (n, KeyCode::Down));
        let up = names.iter().rev().map(|n| (n, KeyCode::Up));
        for (name, key) in down.chain(up) {
            let row = selected_in(&mut app, Panel::Limits, size, name);
            assert!(row.contains(name.as_str()), "{size:?} {name}: {row}");
            press(&mut app, key);
        }
        // Back at the top: the headings too.
        let buf = show(&mut app, size);
        let all = text(&buf, rect_of(&app, Panel::Limits));
        assert!(all.contains("CLAUDE CODE"), "{size:?}:\n{all}");
    }
}

/// The line under the last row (the sections left out) is reached with the last row.
#[test]
fn limits_seats_ends_with_its_last_line() {
    let t = tempfile::tempdir().unwrap();
    let mut app = many_seats(&t);
    let empty = Seat::agy("agy", PathBuf::from("/home/alice/.agy"));
    app.analytics.seats = vec![crate::tui::SeatRow {
        id: empty.id.clone(),
        label: empty.label.clone(),
        harness: empty.harness,
        account: None,
        login: None,
        email: None,
        live: 0,
        today_cost: 0.0,
        today_requests: 0,
        week_cost: 0.0,
        state: Default::default(),
        empty: true,
    }];
    app.seats.push(empty);
    app.focus = Panel::Limits;
    press(&mut app, KeyCode::End);
    let row = selected_in(&mut app, Panel::Limits, (160, 81), "last");
    assert!(row.contains("cdx-05"), "{row}");
    let buf = show(&mut app, (160, 81));
    let all = text(&buf, rect_of(&app, Panel::Limits));
    assert!(all.contains("hidden: Antigravity"), "{all}");
}

#[test]
fn the_login_picker_follows_the_selection() {
    let t = tempfile::tempdir().unwrap();
    for size in [(80, 24), (80, 12)] {
        let mut app = many_seats(&t);
        app.focus = Panel::Limits;
        // What Enter on a saved login opens: its harness's 20 seats. Opened directly, as Enter is
        // refused on macOS (Claude Code's logins are in the Keychain there).
        app.vault.picker = Some(crate::tui::vault_ui::Picker {
            what: crate::tui::vault_ui::PickFor::Login("login-00".into()),
            items: app.seats_for("login-00"),
            sel: 0,
        });
        for i in 0..20 {
            let name = format!("seat-{i:02}");
            let buf = show(&mut app, size);
            let rows = selected(&app, &buf, buf.area);
            assert!(
                rows.iter().any(|r| r.contains(&format!("▸ {name}"))),
                "{size:?} {name}: {}",
                text(&buf, buf.area)
            );
            let all = text(&buf, buf.area);
            assert!(all.contains("Esc cancel"), "the keys stay: {all}");
            press(&mut app, KeyCode::Down);
        }
    }
}

#[test]
fn attention_follows_the_selection_into_the_events() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        app.analytics.problems = (0..12).map(|i| format!("problem-{i:02}")).collect();
        for i in (0..9).rev() {
            app.log_event("·", format!("event-{i:02}"), Tone::Info);
        }
        app.focus = Panel::Attention;
        // 80×24 has no room for the panel beside the others: zoomed.
        if size == (80, 24) {
            app.zoom = Some(Panel::Attention);
        }
        let alerts = app.attention().len();
        assert_eq!(alerts, 12);
        for i in 0..alerts + 9 {
            let row = selected_in(&mut app, Panel::Attention, size, &format!("row {i}"));
            let want = if i < alerts { "problem-" } else { "event-" };
            assert!(row.contains(want), "{size:?} row {i}: {row}");
            press(&mut app, KeyCode::Down);
        }
        // Alerts that are gone take the cursor with them, not off the list.
        app.analytics.problems.clear();
        let row = selected_in(&mut app, Panel::Attention, size, "fewer alerts");
        assert!(row.contains("event-08"), "{size:?}: {row}");
        press(&mut app, KeyCode::Up);
        let row = selected_in(&mut app, Panel::Attention, size, "one up");
        assert!(row.contains("event-07"), "{size:?}: {row}");
    }
}

#[test]
fn projects_follows_the_selection_when_the_list_gets_shorter() {
    let t = tempfile::tempdir().unwrap();
    let projects = |n: usize| -> Vec<crate::tui::ProjectRow> {
        (0..n)
            .map(|i| crate::tui::ProjectRow {
                name: format!("proj-{i:02}"),
                period: 1.0,
                ..Default::default()
            })
            .collect()
    };
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        app.tab = Tab::Spend;
        app.focus = Panel::Projects;
        app.analytics.projects = projects(50);
        for i in 0..50 {
            let row = selected_in(&mut app, Panel::Projects, size, &format!("row {i}"));
            assert!(row.contains(&format!("proj-{i:02}")), "{size:?}: {row}");
            press(&mut app, KeyCode::Down);
        }
        // Another period has three projects: the cursor is on the last, and ↑ moves it at once.
        app.analytics.projects = projects(3);
        let row = selected_in(&mut app, Panel::Projects, size, "shorter");
        assert!(row.contains("proj-02"), "{size:?}: {row}");
        press(&mut app, KeyCode::Up);
        let row = selected_in(&mut app, Panel::Projects, size, "shorter, up");
        assert!(row.contains("proj-01"), "{size:?}: {row}");
    }
}

/// Every page of EFFICIENCY can be reached, however many the size makes, and ↑ leaves the last
/// one at once.
#[test]
fn efficiency_reaches_its_last_page() {
    let t = tempfile::tempdir().unwrap();
    let mut most = 0;
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        app.tab = Tab::Spend;
        app.focus = Panel::Efficiency;
        let stats: Vec<crate::index::insights::ToolStat> = (0..8)
            .map(|i| crate::index::insights::ToolStat {
                name: format!("tool-{i}"),
                calls: 10,
                hours: 1.0,
                ..Default::default()
            })
            .collect();
        app.analytics.efficiency = Some(crate::index::insights::Efficiency {
            tools: stats.clone(),
            commands: stats,
            ..Default::default()
        });
        let page = |app: &mut App| -> (usize, usize) {
            let buf = show(app, size);
            let r = rect_of(app, Panel::Efficiency);
            let title = row_text(&buf, r, r.y);
            let Some((_, p)) = title.split_once("page ") else {
                return (1, 1);
            };
            let (i, n) = p.split(' ').next().unwrap().split_once('/').unwrap();
            (i.parse().unwrap(), n.parse().unwrap())
        };
        let (_, n) = page(&mut app);
        most = most.max(n);
        for _ in 0..n + 3 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(page(&mut app), (n, n), "{size:?}");
        press(&mut app, KeyCode::Up);
        assert_eq!(page(&mut app), (n.max(2) - 1, n), "{size:?}");
    }
    assert!(most > 3, "some size has more than three pages: {most}");
}

/// HISTORY's 14 days do not fit a narrow panel: the picked day (today at first) is one of those
/// shown.
#[test]
fn history_shows_the_picked_day() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        app.tab = Tab::Spend;
        app.focus = Panel::History;
        for back in 0..14 {
            let day = (chrono::Local::now().date_naive() - chrono::Duration::days(back))
                .format("%d")
                .to_string();
            let buf = show(&mut app, size);
            let r = rect_of(&app, Panel::History);
            // Its label is on the accent colour (below the title, which is too).
            let label: String = (r.top() + 1..r.bottom())
                .flat_map(|y| (r.left()..r.right()).map(move |x| (x, y)))
                .filter(|p| buf[*p].bg == app.theme.accent)
                .map(|p| buf[p].symbol())
                .collect();
            assert_eq!(label.trim(), day, "{size:?}:\n{}", text(&buf, r));
            press(&mut app, KeyCode::Left);
        }
    }
}

/// `n` sessions of a main thread and two subagents.
fn agents(n: usize) -> Vec<crate::live::Agent> {
    let one = |s: usize, id: &str| crate::live::Agent {
        seat: crate::core::ids::SeatId::from_stored("0123456789abcdef"),
        seat_label: "work".into(),
        harness: Harness::Claude,
        session_id: crate::core::ids::SessionId::new(format!("s{s:02}")),
        agent_id: id.into(),
        parent: (!id.is_empty()).then(String::new),
        depth: u32::from(!id.is_empty()),
        name: format!("agent-{s:02}{id}"),
        agent_type: None,
        project: "shop".into(),
        project_key: None,
        checkout: None,
        model: None,
        effort: None,
        state: State::Idle,
        since: Utc::now(),
        last_activity: Utc::now(),
        cost: 1.5,
        requests: 3,
        unpriced: false,
        context_tokens: 1000,
        spark: Vec::new(),
        lane: Vec::new(),
        pane: None,
        pid: None,
        account: None,
        first_seen: Utc::now(),
        session_cost: 2.0,
        session_burn: 0.5,
        cpu: 0.0,
        memory: 0,
        last_request_ts: None,
    };
    (0..n)
        .flat_map(|s| ["", "a", "b"].map(|id| one(s, id)))
        .collect()
}

/// A click selects the agent drawn on that line: the rules between sessions are lines too (they
/// were not counted, so a click below the first one took an agent further down), scrolled or not.
#[test]
fn a_click_selects_the_agent_under_it() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        for downs in [0, 40] {
            let mut app = new_app(Vec::new(), &t);
            app.snapshot.agents = agents(20);
            for _ in 0..downs {
                press(&mut app, KeyCode::Down);
            }
            let start = app.selected_key.clone();
            let buf = show(&mut app, size);
            let r = rect_of(&app, Panel::Swarm);
            let mut clicked = 0;
            for y in r.top() + 1..r.bottom() - 1 {
                app.selected_key = start.clone();
                app.on_mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: r.x + 5,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                });
                let line = row_text(&buf, r, y);
                match line.split_whitespace().find(|w| w.starts_with("agent-")) {
                    Some(name) => {
                        assert_eq!(app.selected_agent().unwrap().name, name, "{size:?}: {line}");
                        clicked += 1;
                    }
                    None => assert_eq!(app.selected_key, start, "{size:?}: {line}"),
                }
            }
            assert!(clicked >= 3, "{size:?}: {clicked}");
        }
    }
}

/// The number after `arrow` in the bottom border of `r` (0: no mark).
fn hidden(buf: &Buffer, r: Rect, arrow: char) -> usize {
    let border = row_text(buf, r, r.bottom() - 1);
    border.split_once(arrow).map_or(0, |(_, x)| {
        x.split_whitespace().next().unwrap().parse().unwrap()
    })
}

/// The bottom border counts the rows above and below that do not fit.
#[test]
fn lists_say_how_many_rows_do_not_fit() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = many_seats(&t);
        app.snapshot.agents = agents(20);
        for (p, names, total) in [
            (Panel::Limits, &["seat-", "login-", "cdx-"][..], 38),
            (Panel::Swarm, &["agent-"][..], 60),
        ] {
            app.focus = p;
            for _ in 0..total {
                let buf = show(&mut app, size);
                let r = rect_of(&app, p);
                let shown = (r.top() + 1..r.bottom() - 1)
                    .filter(|y| {
                        let l = row_text(&buf, r, *y);
                        names.iter().any(|n| l.contains(n))
                    })
                    .count();
                let (above, below) = (hidden(&buf, r, '↑'), hidden(&buf, r, '↓'));
                assert_eq!(above + shown + below, total, "{size:?}:\n{}", text(&buf, r));
                press(&mut app, KeyCode::Down);
            }
            let buf = show(&mut app, size);
            assert_eq!(hidden(&buf, rect_of(&app, p), '↓'), 0, "{size:?}: the end");
        }
    }
    // Everything fits: no mark.
    let mut app = new_app(Vec::new(), &t);
    app.snapshot.agents = agents(1);
    let buf = show(&mut app, (326, 81));
    for p in [Panel::Limits, Panel::Swarm, Panel::Projects, Panel::Models] {
        let border = row_text(&buf, rect_of(&app, p), rect_of(&app, p).bottom() - 1);
        assert!(!border.contains("more"), "{p:?}: {border}");
    }
}

/// Presses ↓ until the panel stops moving; what was on screen on the way, and the last mark.
fn scroll_through(app: &mut App, p: Panel, size: (u16, u16)) -> String {
    let mut seen = String::new();
    for _ in 0..300 {
        let buf = show(app, size);
        let r = rect_of(app, p);
        seen.push_str(&text(&buf, r));
        if hidden(&buf, r, '↓') == 0 {
            press(app, KeyCode::Up);
            let up = show(app, size);
            let moved = text(&up, r) != text(&buf, r);
            assert_eq!(moved, hidden(&buf, r, '↑') > 0, "{size:?}: ↑ moves at once");
            return seen;
        }
        press(app, KeyCode::Down);
    }
    panic!("{size:?}: no end to {p:?}");
}

#[test]
fn models_and_system_scroll_to_their_last_line() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        app.tab = Tab::Spend;
        app.focus = Panel::Models;
        let model = |i: usize| format!("model-{i:02}");
        app.analytics.by_model = (0..25)
            .map(|i| crate::tui::Row {
                key: model(i),
                label: model(i),
                requests: 1,
                usage: Default::default(),
                cost: 1.0,
                unpriced: 0,
                pending: 0,
            })
            .collect();
        app.analytics.project_model = (0..30)
            .map(|i| (format!("proj-{i:02}"), model(0), 30.0 - i as f64))
            .collect();
        let seen = scroll_through(&mut app, Panel::Models, size);
        for want in (0..25)
            .map(model)
            .chain((0..30).map(|i| format!("proj-{i:02}")))
        {
            assert!(seen.contains(&want), "{size:?}: {want}");
        }

        app.tab = Tab::System;
        app.zoom = Some(Panel::System);
        app.focus = Panel::System;
        app.system.instances = (0..60)
            .map(|i| ("work".into(), format!("proc-{i:02}"), 1, 1.0, 1, Vec::new()))
            .collect();
        let seen = scroll_through(&mut app, Panel::System, size);
        for i in 0..60 {
            assert!(seen.contains(&format!("proc-{i:02}")), "{size:?}: {i}");
        }
        assert!(seen.contains("index  "), "{size:?}: the other column's end");
    }
}

/// Every word of the help is reached on every screen: pages by Tab, the rest by ↓.
#[test]
fn the_help_scrolls_to_its_last_line() {
    let t = tempfile::tempdir().unwrap();
    for size in SIZES {
        let mut app = new_app(Vec::new(), &t);
        let mut seen = String::new();
        press(&mut app, KeyCode::Char('?'));
        for page in 0..2 {
            for i in 0..200 {
                let buf = show(&mut app, size);
                seen.push_str(&text(&buf, buf.area));
                if i >= app.help_places {
                    break;
                }
                press(&mut app, KeyCode::Down);
            }
            assert_eq!(app.help_scroll + 1, app.help_places, "{size:?} page {page}");
            press(&mut app, KeyCode::Tab);
            assert_eq!(app.help_scroll, 0);
        }
        let screen: String = seen.split_whitespace().collect::<Vec<_>>().join(" ");
        for want in [
            "until restarted",                    // the keys' last line
            "Claude Code limits are per account", // the legend's last line
            "shows it",                           // the end of its longest line
        ] {
            assert!(screen.contains(want), "{size:?}: {want}");
        }
        press(&mut app, KeyCode::Esc);
        assert!(!app.help);
    }
}
