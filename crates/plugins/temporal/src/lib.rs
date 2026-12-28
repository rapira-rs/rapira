#[cfg(feature = "temporal")]
mod ffi;
#[cfg(feature = "temporal")]
mod runtime;

#[cfg(feature = "temporal")]
unsafe extern "C" {
    pub fn rapira_temporal_register_classes();
    pub fn rapira_temporal_rshutdown();
    pub fn rapira_temporal_forget();
}
