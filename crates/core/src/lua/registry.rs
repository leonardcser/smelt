//! Named registrations that layer: registering a name again covers the
//! earlier entry, and removing the newer one uncovers it.

/// Entries by name, in the order their names were first registered. Each
/// registration gets a token, so removing it never touches another one of the
/// same name.
pub struct Registry<T> {
    slots: Vec<Slot<T>>,
    next_token: u64,
}

struct Slot<T> {
    name: String,
    /// Never empty. The last layer is the visible entry.
    layers: Vec<(u64, T)>,
}

impl<T> Default for Registry<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            next_token: 0,
        }
    }
}

impl<T> Registry<T> {
    /// Make `value` the visible entry of `name`, and return the token that
    /// removes it.
    pub fn register(&mut self, name: impl Into<String>, value: T) -> u64 {
        self.register_after(name, value, None)
    }

    /// Like [`Self::register`], but a new name goes right after `after` when
    /// that is registered. A known name keeps its place.
    pub fn register_after(
        &mut self,
        name: impl Into<String>,
        value: T,
        after: Option<&str>,
    ) -> u64 {
        let name = name.into();
        let token = self.next_token;
        self.next_token += 1;
        match self.position(&name) {
            Some(index) => self.slots[index].layers.push((token, value)),
            None => {
                let index = after
                    .and_then(|after| self.position(after))
                    .map_or(self.slots.len(), |index| index + 1);
                self.slots.insert(
                    index,
                    Slot {
                        name,
                        layers: vec![(token, value)],
                    },
                );
            }
        }
        token
    }

    /// Remove the entry `token` stands for, visible or covered. Returns
    /// whether it was still registered.
    pub fn remove(&mut self, name: &str, token: u64) -> bool {
        let Some(index) = self.position(name) else {
            return false;
        };
        let layers = &mut self.slots[index].layers;
        let Some(layer) = layers.iter().position(|(id, _)| *id == token) else {
            return false;
        };
        layers.remove(layer);
        if layers.is_empty() {
            self.slots.remove(index);
        }
        true
    }

    pub fn get(&self, name: &str) -> Option<&T> {
        self.position(name).map(|index| self.slots[index].visible())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.position(name).is_some()
    }

    /// The visible entries with their names.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.slots
            .iter()
            .map(|slot| (slot.name.as_str(), slot.visible()))
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.slots.iter().map(|slot| slot.name.as_str())
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().map(Slot::visible)
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn clear(&mut self) {
        self.slots.clear();
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.slots.iter().position(|slot| slot.name == name)
    }
}

impl<T> Slot<T> {
    fn visible(&self) -> &T {
        &self.layers.last().expect("a slot has a layer").1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visible(registry: &Registry<u8>) -> Vec<(&str, u8)> {
        registry
            .iter()
            .map(|(name, value)| (name, *value))
            .collect()
    }

    #[test]
    fn removing_a_registration_uncovers_the_one_below() {
        let mut registry = Registry::default();
        let first = registry.register("a", 1);
        let second = registry.register("a", 2);
        assert_eq!(registry.get("a"), Some(&2));
        assert!(registry.remove("a", second));
        assert_eq!(registry.get("a"), Some(&1));
        assert!(!registry.remove("a", second));
        assert!(registry.remove("a", first));
        assert!(!registry.contains("a"));
    }

    #[test]
    fn removing_a_covered_registration_keeps_the_visible_one() {
        let mut registry = Registry::default();
        let first = registry.register("a", 1);
        let second = registry.register("a", 2);
        assert!(registry.remove("a", first));
        assert_eq!(registry.get("a"), Some(&2));
        assert!(registry.remove("a", second));
        assert!(registry.is_empty());
    }

    #[test]
    fn names_keep_their_place_and_new_ones_can_follow_another() {
        let mut registry = Registry::default();
        registry.register("a", 1);
        registry.register("b", 2);
        registry.register_after("c", 3, Some("a"));
        registry.register_after("a", 4, Some("b"));
        registry.register_after("d", 5, Some("missing"));
        assert_eq!(visible(&registry), [("a", 4), ("c", 3), ("b", 2), ("d", 5)]);
    }
}
