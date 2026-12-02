#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Visibility {
    #[default]
    Normal,
    Hidden,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub metadata: Metadata,
    pub visibility: Visibility,
    pub uri: String,
    pub name: String,
    pub video: bool,
    pub size: u64,
    pub modified: u64,
    pub date: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Capture {
    #[default]
    Unknown,
    Camera,
    Screenshot,
    ScreenRecording,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Unknown,
    NativeCamera,
    Imported,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub capture: Capture,
    pub origin: Origin,
    pub camera_make: String,
    pub camera_model: String,
    // App that added the asset, not necessarily the app visible on screen.
    pub source_app: String,
    pub source_bundle: String,
}
