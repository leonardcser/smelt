//! The UIs that show the session to a user. The session needs none to work.
use smelt_control::ViewerPresence;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

pub struct Viewers {
    present: Vec<Present>,
    connections: u64,
    lost: (UnboundedSender<u64>, UnboundedReceiver<u64>),
}

struct Present {
    connection: u64,
    viewer: ViewerPresence,
}

/// The connection of a viewer. Dropping it tells the session.
pub(crate) struct Presence {
    connection: u64,
    lost: UnboundedSender<u64>,
}

impl Drop for Presence {
    fn drop(&mut self) {
        let _ = self.lost.send(self.connection);
    }
}

impl Default for Viewers {
    fn default() -> Self {
        Self {
            present: Vec::new(),
            connections: 0,
            lost: unbounded_channel(),
        }
    }
}

impl Viewers {
    pub(crate) fn join(&mut self, viewer: ViewerPresence) -> Presence {
        self.connections += 1;
        // Its last connection may not have noticed yet that it is lost.
        self.leave(&viewer.id);
        self.present.push(Present {
            connection: self.connections,
            viewer,
        });
        Presence {
            connection: self.connections,
            lost: self.lost.0.clone(),
        }
    }

    pub(crate) fn leave(&mut self, id: &str) {
        self.present.retain(|present| present.viewer.id != id);
    }

    /// `viewer` says how it is now.
    pub(crate) fn update(&mut self, viewer: ViewerPresence) {
        let mut present = self.present.iter_mut();
        if let Some(present) = present.find(|present| present.viewer.id == viewer.id) {
            present.viewer = viewer;
        }
    }

    /// Waits until a viewer that was present lost its connection. Cancel safe.
    pub async fn lost(&mut self) {
        while let Some(connection) = self.lost.1.recv().await {
            let before = self.present.len();
            self.present
                .retain(|present| present.connection != connection);
            if self.present.len() < before {
                return;
            }
        }
    }

    /// The viewers in front of a user. A preview is one only while it is used.
    fn used(&self) -> impl DoubleEndedIterator<Item = &ViewerPresence> {
        let viewers = self.present.iter().map(|present| &present.viewer);
        viewers.filter(|viewer| !viewer.preview || viewer.focused || viewer.holds.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.used().next().is_none()
    }

    /// The process on this machine that shows the session, the latest one if
    /// there are more.
    pub fn window(&self) -> Option<u32> {
        self.used().rev().find_map(|viewer| viewer.pid)
    }

    /// Why ending the session would lose something in a viewer.
    pub fn holds(&self) -> Option<&str> {
        self.used().find_map(|viewer| viewer.holds.as_deref())
    }

    /// Whether the user looks at a viewer, if there is one.
    pub fn focused(&self) -> Option<bool> {
        let focused = self.used().any(|viewer| viewer.focused);
        (!self.is_empty()).then_some(focused)
    }
}

#[cfg(test)]
fn viewer(pid: u32, focused: bool, preview: bool) -> ViewerPresence {
    ViewerPresence {
        id: pid.to_string(),
        pid: Some(pid),
        focused,
        preview,
        holds: None,
    }
}

#[tokio::test]
async fn a_viewer_that_connects_again_stays_present() {
    let viewer = |focused| viewer(7, focused, false);
    let mut viewers = Viewers::default();
    let first = viewers.join(viewer(true));
    let second = viewers.join(viewer(false));
    drop(first);
    let lost = std::time::Duration::from_millis(1);
    assert!(tokio::time::timeout(lost, viewers.lost()).await.is_err());
    assert_eq!(
        (viewers.window(), viewers.focused()),
        (Some(7), Some(false))
    );
    drop(second);
    viewers.lost().await;
    assert_eq!((viewers.window(), viewers.focused()), (None, None));
}

#[test]
fn a_preview_counts_as_a_viewer_only_while_it_is_used() {
    let mut viewers = Viewers::default();
    let _preview = viewers.join(viewer(7, false, true));
    assert!(viewers.is_empty());
    viewers.update(viewer(7, true, true));
    assert_eq!((viewers.window(), viewers.focused()), (Some(7), Some(true)));
    viewers.update(ViewerPresence {
        holds: Some("a draft".into()),
        ..viewer(7, false, true)
    });
    assert_eq!(viewers.window(), Some(7));
    assert_eq!(viewers.holds(), Some("a draft"));
}
