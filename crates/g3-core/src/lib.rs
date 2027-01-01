pub mod error;
pub mod firmware;
pub mod hid;
pub mod protocol;

pub use error::{G3Error, Result};
pub use firmware::{
    device_id_matches_firmware, device_id_matches_text, extract_model_stem, pack_v2_container,
    ArmVectorTable, FirmwareFormat, FirmwareImage, FirmwareSummary, G3_CONTAINER_MAGIC,
    MAX_FIRMWARE_SIZE, MIN_FIRMWARE_SIZE,
};
pub use hid::{
    discover_devices, is_godox_iap_device, HidApiTransport, HidDeviceInfo, HidTransport, G3_PID,
    G3_VID,
};
pub use protocol::{
    build_g3_block_header, build_g3_frame, pad_g3_block, parse_g3_response, probe_device,
    probe_device_for_flash, FlashOptions, FlashProgress, FlashStage, FlashSummary, G3Flasher,
    ProbeResult, G3_BLOCK_SIZE, G3_CMD_BLOCK_LEGACY, G3_CMD_BLOCK_V2, G3_CMD_PREPARE, G3_CMD_PROBE,
    G3_CMD_START, G3_REPORT_SIZE, G3_RESP_PROBE_V2,
};
