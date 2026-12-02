use gio::{File, prelude::*};

pub fn candidates(file: &File) -> Vec<File> {
    let uri = file.uri();
    if !uri.starts_with("afc://") {
        return Vec::new();
    }
    let Some((device, relative)) = uri.split_once("/DCIM/") else {
        return Vec::new();
    };
    let directory = format!("{device}/PhotoData/Thumbnails/V2/DCIM/{relative}");
    ["5005.JPG", "5003.JPG", "5005.jpg", "5003.jpg"]
        .iter()
        .map(|name| File::for_uri(&format!("{directory}/{name}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_keep_media_extension_and_uri_escaping() {
        for name in ["IMG_0001.HEIC", "IMG_0002.MOV", "Screen%20Shot.PNG"] {
            let source = File::for_uri(&format!("afc://test-phone/DCIM/100APPLE/{name}"));
            let candidates = candidates(&source);
            assert_eq!(candidates.len(), 4);
            assert_eq!(
                candidates[0].uri(),
                format!("afc://test-phone/PhotoData/Thumbnails/V2/DCIM/100APPLE/{name}/5005.JPG")
            );
            assert_eq!(
                candidates[1].uri(),
                format!("afc://test-phone/PhotoData/Thumbnails/V2/DCIM/100APPLE/{name}/5003.JPG")
            );
            assert!(candidates.iter().all(|candidate| candidate != &source));
        }
        assert!(
            candidates(&File::for_uri(
                "gphoto2://camera/DCIM/100APPLE/IMG_0001.JPG"
            ))
            .is_empty()
        );
        assert!(candidates(&File::for_uri("afc://test-phone/Documents/file.JPG")).is_empty());
    }
}
