//! Sidebar footer with the session location.

use opencode_plugin::abi::v2::{Node, Place, Surface};
use opencode_plugin::abi::{self, Click, Command, Placement, Span, Wrap};
use opencode_plugin::slot;
use serde_json::json;

use super::kept;

pub fn plugin() -> abi::Plugin {
    abi::Plugin { id: "opencode.sidebar.footer", setup }
}

const DISMISS: &str = "sidebar.footer.dismiss";
const KEY: &str = "getting-started";
const ROOT: &str = "footer";

fn setup(setup: &mut abi::Setup) -> Result<(), String> {
    setup.storage_key(KEY);
    setup.command(Command::new(DISMISS), |host, _| {
        host.storage_merge(KEY, serde_json::Map::from_iter([("dismissed".to_owned(), json!(true))]));
    });
    setup.surface(Surface::new("footer", Place::Slot(Placement::append(slot::SIDEBAR_FOOTER)), |cx| {
        let session = cx.input.slot.as_ref().and_then(|slot| slot.session_id.as_deref()).unwrap_or_default();
        let changed = &cx.input.changed;
        if !(changed.all || changed.local || changed.size || changed.session(session) || !changed.locations.is_empty())
        {
            return kept(ROOT);
        }
        view(cx.read, session).with_id(ROOT)
    }));
    Ok(())
}

fn view(read: &dyn abi::Read, session: &str) -> Node {
    let info = read.info();
    let location = read
        .session(session)
        .map(|session| abi::LocationRef { directory: session.info.location.directory.0, workspace: None })
        .unwrap_or(info.location);
    let branch = read.vcs(Some(&location)).and_then(|vcs| vcs.branch.current);
    let home = opencode_local::paths::home();
    let directory = opencode_ui::path::abbreviate_home(&location.directory, &home);
    let value = match branch {
        Some(branch) => format!("{directory}:{branch}"),
        None => directory,
    };
    let path = Node::text([Span::new(crate::dialogs::open::truncate_file_path(&value, 38))])
        .fg("text.muted")
        .hover_fg("text.base")
        .wrap(Wrap::None)
        .truncate()
        .on_click(Click::command("workspace.directory").input(location.directory));
    Node::column(vec![Node::column(vec![path])]).gap(1)
}
