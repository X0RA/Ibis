use super::{Device, Message, Request};

pub struct Job;

pub fn discover() -> Result<Vec<Device>, String> {
    Ok(Vec::new())
}

pub fn start(_request: Request, emit: impl Fn(Message) + Send + 'static) -> Result<Job, String> {
    emit(Message::Error(
        "Camera and phone import is currently only implemented on Linux and macOS.".into(),
    ));
    emit(Message::Exit);
    Ok(Job)
}
