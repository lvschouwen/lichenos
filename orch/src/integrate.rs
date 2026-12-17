use crate::client::Res;
use crate::daemon::Inner;
use crate::proto::Reply;
use serde_json::Value;

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// show
    List,
}

pub fn cli(_cmd: Option<Cmd>, _json: bool) -> Res<i32> {
    Err("not built yet".into())
}

pub fn answer(_inner: &mut Inner, _op: &str, _arg: &Value) -> Option<Reply> {
    None
}

pub fn tick(_inner: &mut Inner) -> Vec<crate::ext::Task> {
    vec![]
}
