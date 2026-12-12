use crate::error::Result;

#[derive(Debug, Clone, Copy)]
pub struct CanFrame {
    /// 帧时间戳，单位纳秒。
    pub timestamp_ns: u64,
    /// CAN 通道号，从 0 开始。
    pub channel: u16,
    /// 原始 CAN ID，不包含扩展帧标志。
    pub id: u32,
    /// 是否为 29 位扩展 ID；否则为 11 位标准 ID。
    pub is_extended: bool,
    /// 是否为远程帧。
    pub is_rtr: bool,
    /// 是否为错误帧。
    pub is_error_frame: bool,
    /// 是否为 CAN FD 帧。
    pub is_fd: bool,
    /// 原始 DLC 编码，范围 0..=15。
    pub dlc: u8,
    /// payload 的有效字节数，范围 0..=64。
    pub len: u8,
    /// payload 缓冲区，仅前 `len` 个字节有效。
    pub data: [u8; 64],
}

impl Default for CanFrame {
    fn default() -> Self {
        Self {
            timestamp_ns: 0,
            channel: 0,
            id: 0,
            is_extended: false,
            is_rtr: false,
            is_error_frame: false,
            is_fd: false,
            dlc: 0,
            len: 0,
            data: [0; 64],
        }
    }
}

impl CanFrame {
    #[inline]
    pub fn payload(&self) -> &[u8] {
        &self.data[..self.len as usize]
    }
}

pub trait CanFrameSource {
    fn next_frame_into(&mut self, out: &mut CanFrame) -> Result<bool>;

    /// 文件头记录的采集起始时间，表示为 Unix 纳秒时间戳。
    fn start_time_ns(&self) -> Option<i64> {
        None
    }
}
