//! How the window's width is shared out between the sidebar, the worktree
//! list and the page of the selected worktree.
//!
//! Pure functions of the width and what the user wants open, so they can be
//! tested without a window. Everything that draws or measures a pane asks
//! here, through `chrome::WtmApp::panes`.

use crate::detail_panel::DetailTab;
use crate::theme;

/// The list beside an open page: room for a branch name and its status.
pub const LIST_WIDTH: f32 = 304.0;

/// How far the list gives way before the sidebar hides.
const LIST_MIN_WIDTH: f32 = 264.0;

/// The desk that shows to the right of the page.
pub const PAGE_MARGIN: f32 = theme::SPACE_8;

/// What is on screen and how wide, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Panes {
    pub sidebar: bool,
    pub list: f32,
    /// The page of the selected worktree.
    pub detail: Option<f32>,
}

/// The narrowest a page stays usable. A diff needs more room than facts do.
fn page_min_width(tab: DetailTab) -> f32 {
    match tab {
        DetailTab::Details => 320.0,
        DetailTab::Files | DetailTab::Changes => 520.0,
    }
}

/// Share out `window_width`. `detail` is the tab of the page, if one is open.
///
/// The page takes all the room the other two leave. When it would get too
/// little, first the list narrows, then the sidebar hides. That never changes
/// the user's own choice: in a wider window, or on a tab that needs less, the
/// sidebar is back.
pub fn panes(window_width: f32, sidebar_wanted: bool, detail: Option<DetailTab>) -> Panes {
    let beside = |sidebar: bool| {
        let taken = if sidebar { theme::SIDEBAR_WIDTH } else { 0.0 };
        (window_width - taken).max(0.0)
    };
    let Some(tab) = detail else {
        return Panes {
            sidebar: sidebar_wanted,
            list: beside(sidebar_wanted),
            detail: None,
        };
    };
    let needed = page_min_width(tab) + PAGE_MARGIN;
    let sidebar = sidebar_wanted && beside(true) >= LIST_MIN_WIDTH + needed;
    let room = beside(sidebar);
    let list = (room - needed).clamp(LIST_MIN_WIDTH, LIST_WIDTH);
    Panes {
        sidebar,
        list,
        detail: Some((room - list - PAGE_MARGIN).max(0.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABS: [DetailTab; 3] = [DetailTab::Details, DetailTab::Files, DetailTab::Changes];

    /// The smallest window `main.rs` allows.
    const MIN_WINDOW: f32 = 820.0;

    #[test]
    fn every_pane_is_usable_at_every_window_width() {
        for tab in TABS {
            for wanted in [true, false] {
                for width in (MIN_WINDOW as u32..=2400).map(|w| w as f32) {
                    let panes = panes(width, wanted, Some(tab));
                    let page = panes.detail.unwrap();
                    assert!(page >= page_min_width(tab), "{width} {tab:?}: {panes:?}");
                    assert!(
                        (LIST_MIN_WIDTH..=LIST_WIDTH).contains(&panes.list),
                        "{width} {tab:?}: {panes:?}"
                    );
                    let sidebar = if panes.sidebar {
                        theme::SIDEBAR_WIDTH
                    } else {
                        0.0
                    };
                    let total = sidebar + panes.list + page + PAGE_MARGIN;
                    assert_eq!(total, width, "{tab:?}: {panes:?}");
                    assert!(wanted || !panes.sidebar, "a hidden sidebar stays hidden");
                }
            }
        }
    }

    #[test]
    fn the_sidebar_makes_way_only_for_a_wide_tab_that_does_not_fit() {
        let sidebar = |width, tab| panes(width, true, tab).sidebar;
        assert!(sidebar(MIN_WINDOW, None));
        assert!(sidebar(MIN_WINDOW, Some(DetailTab::Details)));
        assert!(!sidebar(1003.0, Some(DetailTab::Changes)));
        assert!(sidebar(1004.0, Some(DetailTab::Changes)));
    }

    #[test]
    fn without_a_page_the_list_takes_the_room() {
        let open = panes(1180.0, true, None);
        assert_eq!(open.list, 1180.0 - theme::SIDEBAR_WIDTH);
        assert_eq!(panes(1180.0, false, None).list, 1180.0);
    }

    #[test]
    fn a_window_narrower_than_allowed_does_not_go_negative() {
        assert_eq!(panes(200.0, true, Some(DetailTab::Files)).detail, Some(0.0));
    }
}
