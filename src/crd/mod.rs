pub mod v2;

pub use self::v2::{
    get_api_version, ApplyCondition, ConditionStatus, ConditionType, WardenSecret,
    WardenSecretStatus,
};

pub fn get_kind() -> &'static str {
    return "WardenSecret";
}
