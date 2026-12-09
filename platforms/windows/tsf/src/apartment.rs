use fragile::Sticky;
use windows::Win32::Foundation::RPC_E_WRONG_THREAD;
use windows::core::{Error, Result};

/// 非 agile 的 COM 对象只在创建线程访问和析构其 TSF 状态。
/// Sticky 把状态留在线程本地，外部线程释放引用时也不会在那里析构状态。
pub(crate) struct ApartmentState<T: 'static>(Sticky<T>);

impl<T: 'static> ApartmentState<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Sticky::new(value))
    }

    pub(crate) fn call<R>(&self, call: impl FnOnce(&T) -> Result<R>) -> Result<R> {
        self.0
            .try_with(call)
            .map_err(|_| Error::from_hresult(RPC_E_WRONG_THREAD))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::thread;

    #[test]
    fn state_allows_reentrant_callbacks_only_on_its_creating_thread() {
        let value = Rc::new(Cell::new(false));
        let state = ApartmentState::new(Rc::clone(&value));
        thread::scope(|scope| {
            let foreign = scope.spawn(|| state.call(|_| Ok(()))).join().unwrap();
            assert_eq!(foreign.unwrap_err().code(), RPC_E_WRONG_THREAD);
        });
        state
            .call(|_| {
                state.call(|value| {
                    value.set(true);
                    Ok(())
                })
            })
            .unwrap();
        assert!(value.get());
        drop(state);
        assert_eq!(Rc::strong_count(&value), 1);
    }
}
