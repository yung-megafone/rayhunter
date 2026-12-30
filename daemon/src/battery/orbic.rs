use std::path::Path;

use crate::{
    battery::{BatteryState, is_plugged_in_from_file},
    error::RayhunterError,
};

const BATTERY_LEVEL_FILE: &str = "/sys/kernel/chg_info/level";
/// Nonzero while USB power is connected.
const USB_STATUS_FILE: &str = "/sys/kernel/usbdetect/usb_status";
/// Only set while actively charging, so it reads 0 when plugged in with a full battery.
const CHARGING_STATE_FILE: &str = "/sys/kernel/chg_info/chg_en";

async fn is_plugged_in() -> Result<bool, RayhunterError> {
    match tokio::fs::read_to_string(USB_STATUS_FILE).await {
        Ok(status) => Ok(!matches!(status.trim(), "" | "0")),
        Err(_) => is_plugged_in_from_file(Path::new(CHARGING_STATE_FILE)).await,
    }
}

pub async fn get_battery_state() -> Result<BatteryState, RayhunterError> {
    Ok(BatteryState {
        level: match tokio::fs::read_to_string(&BATTERY_LEVEL_FILE)
            .await
            .map_err(RayhunterError::TokioError)?
            .chars()
            .next()
        {
            Some('1') => Ok(10),
            Some('2') => Ok(25),
            Some('3') => Ok(50),
            Some('4') => Ok(75),
            Some('5') => Ok(100),
            _ => Err(RayhunterError::BatteryLevelParseError),
        }?,
        is_plugged_in: is_plugged_in().await?,
    })
}
