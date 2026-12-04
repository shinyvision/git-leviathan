use super::dialog::model::{Dialog, DialogData};
use crate::services::git::PushTarget;

pub(super) fn data(target: PushTarget) -> Vec<DialogData> {
    let mut fields = vec![
        ("branch_name", target.local_branch),
        ("remote_name", target.remote_name),
        ("remote_branch", target.remote_branch),
    ];
    if let Some(id) = target.rejected_url_id {
        fields.push(("rejected_url_id", id));
    }
    fields
        .into_iter()
        .map(|(id, value)| DialogData {
            id: id.into(),
            value,
        })
        .collect()
}

pub(super) fn read(dialog: &Dialog) -> Option<PushTarget> {
    Some(PushTarget {
        rejected_url_id: dialog.data_value("rejected_url_id").map(str::to_owned),
        local_branch: dialog.data_value("branch_name")?.to_owned(),
        remote_name: dialog.data_value("remote_name")?.to_owned(),
        remote_branch: dialog.data_value("remote_branch")?.to_owned(),
    })
}
