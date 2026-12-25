//! Keeps the size and position of the window when DBFinch quits while minimized.
//! eframe stores a minimized window as one without a size, far outside the screen.

use eframe::Storage;
use serde::Deserialize;

/// Where eframe stores its `WindowSettings`.
const KEY: &str = "window";

/// The part of `WindowSettings` that tells a minimized window.
#[derive(Deserialize)]
struct Stored {
    normal_geometry: Geometry,
}

#[derive(Deserialize)]
struct Geometry {
    inner_size_points: egui::Vec2,
}

#[derive(Default)]
pub struct WindowPlace {
    last: Option<String>,
}

impl WindowPlace {
    /// Starts from what the last run stored.
    pub fn restored(storage: Option<&dyn Storage>) -> Self {
        Self {
            last: storage.filter(|s| !is_minimized(*s)).and_then(|s| s.get_string(KEY)),
        }
    }

    /// Call it when eframe has stored the window and not yet written the file.
    pub fn keep(&mut self, storage: &mut dyn Storage) {
        if !is_minimized(storage) {
            self.last = storage.get_string(KEY);
            return;
        }

        match &self.last {
            Some(last) => storage.set_string(KEY, last.clone()),
            None => storage.remove_string(KEY),
        }
    }
}

fn is_minimized(storage: &dyn Storage) -> bool {
    eframe::get_value::<Stored>(storage, KEY).is_some_and(|stored| {
        let size = stored.normal_geometry.inner_size_points;
        size.x < 1.0 || size.y < 1.0
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    // As eframe 0.38 wrote them on Windows.
    const MINIMIZED: &str = "(normal_geometry:(outer_position_pixels:Some((x:-32000.0,y:-32000.0)),scale_factor:1.25,inner_size_points:(x:0.0,y:0.0)),fullscreen:false,maximized:false)";
    const NORMAL: &str = "(normal_geometry:(outer_position_pixels:Some((x:60.0,y:40.0)),scale_factor:1.25,inner_size_points:(x:1027.2,y:618.4)),fullscreen:false,maximized:false)";
    const MAXIMIZED: &str = "(normal_geometry:(outer_position_pixels:Some((x:60.0,y:40.0)),scale_factor:1.25,inner_size_points:(x:1027.2,y:618.4)),fullscreen:false,maximized:true)";

    #[derive(Default)]
    struct Memory(HashMap<String, String>);

    impl Memory {
        fn with(value: &str) -> Self {
            Self(HashMap::from([(KEY.to_owned(), value.to_owned())]))
        }
    }

    impl Storage for Memory {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }

        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }

        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }

        fn flush(&mut self) {}
    }

    #[test]
    fn a_minimized_window_keeps_its_last_place() {
        let mut place = WindowPlace::default();

        for last in [NORMAL, MAXIMIZED] {
            let mut storage = Memory::with(last);
            place.keep(&mut storage);
            assert_eq!(storage.get_string(KEY).as_deref(), Some(last));

            // Saving twice while minimized must not lose it either.
            for _ in 0..2 {
                storage.set_string(KEY, MINIMIZED.to_owned());
                place.keep(&mut storage);
                assert_eq!(storage.get_string(KEY).as_deref(), Some(last));
            }
        }
    }

    #[test]
    fn a_window_minimized_before_the_first_save_keeps_the_place_of_the_last_run() {
        let mut storage = Memory::with(NORMAL);
        let mut place = WindowPlace::restored(Some(&storage));
        storage.set_string(KEY, MINIMIZED.to_owned());
        place.keep(&mut storage);
        assert_eq!(storage.get_string(KEY).as_deref(), Some(NORMAL));
    }

    #[test]
    fn without_a_known_place_the_next_start_uses_the_default() {
        // 0.3.0 could leave such an entry.
        let mut storage = Memory::with(MINIMIZED);
        let mut place = WindowPlace::restored(Some(&storage));
        place.keep(&mut storage);
        assert_eq!(storage.get_string(KEY), None);

        WindowPlace::restored(None).keep(&mut storage);
        assert_eq!(storage.get_string(KEY), None);
    }

    #[test]
    fn an_unknown_format_is_left_alone() {
        let mut storage = Memory::with("(something:\"else\")");
        WindowPlace::default().keep(&mut storage);
        assert_eq!(storage.get_string(KEY).as_deref(), Some("(something:\"else\")"));
    }
}
