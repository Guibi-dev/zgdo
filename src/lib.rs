#![no_std]

#[cfg(test)]
extern crate std;

#[cfg(not(target_os = "none"))]
pub mod garage;
