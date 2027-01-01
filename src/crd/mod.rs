pub mod v2;

pub use self::v2::{
    ApplyCondition, ConditionStatus, ConditionType, WardenSecret, WardenSecretStatus,
    get_api_version,
};

pub fn get_kind() -> &'static str {
    "WardenSecret"
}
