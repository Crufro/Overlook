pub mod motion;
pub mod tracker;

pub use motion::{point_in_polygon, MotionConfig, MotionDetector, MotionResult};
pub use tracker::{iou, ObjectTracker};
