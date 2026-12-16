use crate::hw_module::HwModule;
use vstd::prelude::*;

#[derive(Default)]
pub struct Register<V: Clone + Default> {
    pub input: V,
    value: V,
}

impl<V: Clone + Default> Register<V> {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn init(v: V) -> Self {
        Self {
            input: v.clone(),
            value: v,
        }
    }
    pub fn connect(&mut self, v: &V) {
        self.input = v.clone();
    }
    pub fn value(&self) -> &V {
        &self.value
    }
}
impl<V: Clone + Default> HwModule for Register<V> {
    fn update_local(&mut self) -> Result<(), String> {
        self.value = self.input.clone();
        Ok(())
    }
    fn tick_children(&mut self) -> std::result::Result<(), std::string::String> {
        Ok(())
    }

    fn tick(&mut self) -> std::result::Result<(), std::string::String> {
        self.update_local()
    }
}

/// Host optimisation for an explicitly write-enabled register bank. The
/// owner must track ALL writes to its input bank and commit each dirty slot
/// at the normal clock edge. Unmodified slots already equal their inputs.
impl<T: Clone + Default, const N: usize> Register<[T; N]>
where [T; N]: Default {
    #[inline]
    pub(crate) fn commit_slot(&mut self, idx: usize) {
        self.value[idx] = self.input[idx].clone();
    }
}
