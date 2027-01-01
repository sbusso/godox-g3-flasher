export interface ConnectedDeviceSnapshot {
  connected: boolean;
  flashing: boolean;
  is_v2: boolean;
  device_id: string;
  display_model: string;
  path: string;
  vid_pid: string;
  manufacturer: string;
  product: string;
  serial_number: string;
  error: string | null;
}

export type FirmwareFormat = "v2_container" | "raw_bin";

export interface ArmVectorTable {
  initial_sp: number | null;
  reset_handler: number | null;
  inferred_base: number | null;
  valid: boolean;
}

export interface FirmwareSummary {
  filename: string;
  format: FirmwareFormat;
  file_size: number;
  payload_size: number;
  footer_size: number;
  block_count: number;
  embedded_name: string | null;
  model_hint: string;
  md5_hex: string;
  md5_verified: boolean;
  arm_vector: ArmVectorTable;
  warnings: string[];
}

export type CompatibilityState =
  | "no_device"
  | "compatible"
  | "mismatch"
  | "unsupported_device";

export interface ValidatedFirmwareResponse {
  path: string;
  summary: FirmwareSummary;
  compatibility: CompatibilityState;
  compatibility_message: string | null;
}

export type FlashStage =
  | "probing"
  | "erasing"
  | "writing"
  | "rebooting"
  | "done"
  | "error";

export interface FlashProgress {
  stage: FlashStage;
  block_current: number;
  block_total: number;
  bytes_confirmed: number;
  bytes_total: number;
  percent: number;
  message: string;
  log_line: string | null;
}
