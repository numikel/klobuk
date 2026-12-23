//! The row about a newer release of klobuk.

use super::*;
use crate::update_check::Newer;

const LINE: &str = "new release 0.4.0: https://github.com/numikel/klobuk/releases/tag/v0.4.0";

fn screen(view: View, update: Option<&str>) -> String {
    let mut s = desk(vec![issue("asf-1", "Title of asf-1", Status::Ready)]);
    s.update = update.map(|v| Newer {
        version: v.to_string(),
    });
    s.derive();
    let mut app = App::new(s);
    app.view = view;
    render_to_text(&app, MIN_WIDTH, MIN_HEIGHT)
}

#[test]
fn every_view_shows_one_whole_line_in_the_smallest_window() {
    for view in View::ALL {
        let text = screen(view, Some("0.4.0"));
        let rows: Vec<&str> = text.lines().filter(|l| l.contains("new release")).collect();
        assert_eq!(rows, [format!(" {LINE}")], "{view:?}:\n{text}");
        assert_eq!(text.lines().count(), usize::from(MIN_HEIGHT), "{view:?}");
    }
}

#[test]
fn without_a_newer_release_there_is_no_row() {
    for view in View::ALL {
        let text = screen(view, None);
        assert!(!text.contains("new release"), "{view:?}:\n{text}");
    }
}
