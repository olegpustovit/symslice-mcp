use std::io::{BufReader, stdin, stdout};
use std::path::PathBuf;
use std::sync::Arc;

use symslice_engine::{rpc, service::CodeService};

pub(super) fn run(
    service: Arc<CodeService>,
    root: Option<PathBuf>,
    start: PathBuf,
    profile: rpc::ToolProfile,
    output_schema: bool,
) -> anyhow::Result<()> {
    rpc::serve(
        service,
        Box::new(BufReader::new(stdin())),
        Box::new(stdout()),
        root,
        start,
        profile,
        output_schema,
    )
}
