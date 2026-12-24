use alloc::vec::Vec;
use core::cmp;

use ironrdp_core::{DecodeResult, cast_length, invalid_field_err};
use tracing::error;

use crate::pdu::{DataFirstPdu, DataPdu, DrdynvcDataPdu};

/// 单个动态虚拟通道（DVC）消息重组上限（32 MiB），防止恶意服务端宣称超大 `total_length` 引发 OOM。
const MAX_DVC_MESSAGE_SIZE: usize = 32 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) struct CompleteData {
    total_size: usize,
    data: Vec<u8>,
}

impl CompleteData {
    pub(crate) fn new() -> Self {
        Self {
            total_size: 0,
            data: Vec::new(),
        }
    }

    pub(crate) fn process_data(&mut self, pdu: DrdynvcDataPdu) -> DecodeResult<Option<Vec<u8>>> {
        match pdu {
            DrdynvcDataPdu::DataFirst(data_first) => self.process_data_first_pdu(data_first),
            DrdynvcDataPdu::Data(data) => self.process_data_pdu(data),
        }
    }

    fn process_data_first_pdu(&mut self, data_first: DataFirstPdu) -> DecodeResult<Option<Vec<u8>>> {
        let total_data_size: DecodeResult<_> = cast_length!("DataFirstPdu::length", data_first.length());
        let total_data_size = total_data_size?;
        if self.total_size != 0 || !self.data.is_empty() {
            error!("Incomplete DVC message, it will be skipped");

            self.total_size = 0;
            self.data.clear();
        }
        if total_data_size > MAX_DVC_MESSAGE_SIZE || data_first.data().len() > MAX_DVC_MESSAGE_SIZE {
            return Err(invalid_field_err!(
                "DataFirstPdu::length",
                "length",
                "DVC message exceeds maximum allowed size"
            ));
        }

        if total_data_size == data_first.data().len() {
            Ok(Some(data_first.into_data()))
        } else if data_first.data().len() > total_data_size {
            Err(invalid_field_err!(
                "DataFirstPdu::data",
                "data",
                "initial fragment exceeds declared total length"
            ))
        } else {
            self.total_size = total_data_size;
            self.data = data_first.into_data();

            Ok(None)
        }
    }

    fn process_data_pdu(&mut self, mut data: DataPdu) -> DecodeResult<Option<Vec<u8>>> {
        if self.total_size == 0 && self.data.is_empty() {
            // message is not fragmented
            if data.data().len() > MAX_DVC_MESSAGE_SIZE {
                return Err(invalid_field_err!(
                    "DataPdu::data",
                    "data",
                    "DVC message exceeds maximum allowed size"
                ));
            }
            return Ok(Some(data.into_data()));
        }

        // The message is fragmented and needs to be reassembled.
        match self.data.len().checked_add(data.data().len()) {
            Some(actual_data_length) => {
                if actual_data_length > MAX_DVC_MESSAGE_SIZE {
                    self.total_size = 0;
                    self.data.clear();
                    return Err(invalid_field_err!(
                        "DVC message",
                        "data",
                        "DVC message exceeds maximum allowed size"
                    ));
                }
                match actual_data_length.cmp(&(self.total_size)) {
                    cmp::Ordering::Less => {
                        // this is one of the fragmented messages, just append it
                        self.data.append(data.data_mut());
                        Ok(None)
                    }
                    cmp::Ordering::Equal => {
                        // this is the last fragmented message, need to return the whole reassembled message
                        self.total_size = 0;
                        self.data.append(data.data_mut());
                        Ok(Some(self.data.drain(..).collect()))
                    }
                    cmp::Ordering::Greater => {
                        error!("Actual DVC message size is grater than expected total DVC message size");
                        self.total_size = 0;
                        self.data.clear();
                        Ok(None)
                    }
                }
            }
            _ => {
                self.total_size = 0;
                self.data.clear();
                Err(invalid_field_err!("DVC message", "data", "overflow occurred"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn rejects_oversized_dvc_data_first_length() {
        let mut complete = CompleteData::new();
        let oversized = DataFirstPdu::new(1, (MAX_DVC_MESSAGE_SIZE + 1) as u32, vec![1, 2, 3]);
        assert!(complete.process_data(DrdynvcDataPdu::DataFirst(oversized)).is_err());
        assert_eq!(complete.total_size, 0);
        assert!(complete.data.is_empty());
    }

    #[test]
    fn resets_stale_state_when_new_single_fragment_arrives() {
        let mut complete = CompleteData::new();
        let first = DataFirstPdu::new(1, 10, vec![1, 2]);
        assert!(complete.process_data(DrdynvcDataPdu::DataFirst(first)).unwrap().is_none());
        let next = DataFirstPdu::new(1, 3, vec![4, 5, 6]);
        assert_eq!(
            complete.process_data(DrdynvcDataPdu::DataFirst(next)).unwrap(),
            Some(vec![4, 5, 6])
        );
        assert_eq!(complete.total_size, 0);
    }
}
