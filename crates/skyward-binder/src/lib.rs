pub mod hidl;
pub mod parcel;
pub mod serve;
pub mod service;
pub mod status;

#[cfg(target_os = "android")]
pub mod driver;
#[cfg(any(target_os = "android", test))]
mod wire;

/// Android status `BAD_TYPE` (`UNKNOWN_ERROR + 1`, `-2147483647`), returned when
/// `Parcel::checkInterface` rejects the libbinder header mark.
pub const BAD_TYPE: i32 = i32::MIN + 1;

/// An error status returned directly by the binder driver (`TF_STATUS_CODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverError(pub i32);

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the call failed in the driver with error {}", self.0)
    }
}

impl std::error::Error for DriverError {}
