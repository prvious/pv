use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedResourceUpdateCheck {
    pub managed_resources: Vec<ManagedResourceUpdateCheckTrack>,
}

pub use resources::{
    ManagedResourceUpdateBlocker, ManagedResourceUpdateCheckTrack, ManagedResourceUpdateRevocation,
    ManagedResourceUpdateStatus,
};
