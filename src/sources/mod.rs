//! Schedule sources from the NDOV loket, converted into one GTFS feed.
//!
//! - [`chb`]: the national stop register (Centraal Haltebestand): stop places,
//!   quays, and which operator stop codes belong to which quay.
//! - [`netex`]: operator timetables for bus, tram, metro and ferry (NeTEx,
//!   Dutch profile), one or more files per operator and concession.
//! - [`iff`]: the rail timetable (IFF), covering NS and other train operators.
//!
//! Each parser produces plain structures; [`build`] selects the files that
//! apply to each day and writes a GTFS feed that the regular importer loads.

pub mod build;
pub mod chb;
pub mod days;
pub mod fetch;
pub mod iff;
pub mod netex;
pub mod pipeline;
pub mod rail_shapes;
