//! Classic COM identity for unloadable shell objects.
//!
//! windows-rs 0.62's implement macro also publishes WinRT weak references. A
//! weak-reference vtable can outlive its final strong object and hence our DLL
//! lifetime count. These handlers expose only their documented classic COM IIDs.
//! Interface methods and IUnknown entry thunks still use windows-rs vtables.
use super::*;
use std::ptr::NonNull;
use std::sync::atomic::AtomicU32;

pub(super) trait Interfaces<const N: usize> {
    const TABLES: [(GUID, *const c_void); N];
}

#[repr(C)]
pub(super) struct Object<T, const N: usize> {
    // Each COM interface pointer addresses one pointer-sized slot. The generated
    // thunk for slot i subtracts i slots to recover this allocation's address.
    vtables: [*const c_void; N],
    refs: AtomicU32,
    inner: T,
    _lease: Lease,
}

impl<T: Interfaces<N>, const N: usize> Object<T, N> {
    pub fn create(inner: T) -> IUnknown {
        let object = Box::new(Self {
            vtables: T::TABLES.map(|(_, vt)| vt),
            refs: AtomicU32::new(1),
            inner,
            _lease: Lease::default(),
        });
        // Slot zero is the canonical IUnknown identity for every interface.
        unsafe { IUnknown::from_raw(Box::into_raw(object).cast()) }
    }
}
impl<T, const N: usize> std::ops::Deref for Object<T, N> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner
    }
}
impl<T: Interfaces<N>, const N: usize> IUnknownImpl for Object<T, N> {
    type Impl = T;
    fn get_impl(&self) -> &T {
        &self.inner
    }
    fn get_impl_mut(&mut self) -> &mut T {
        &mut self.inner
    }
    fn into_inner(self) -> T {
        self.inner
    }
    unsafe fn QueryInterface(&self, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        *out = null_mut();
        if iid.is_null() {
            return E_POINTER;
        }
        let slot = if *iid == IUnknown::IID {
            0
        } else if let Some(i) = T::TABLES.iter().position(|(id, _)| id == &*iid) {
            i
        } else {
            return E_NOINTERFACE;
        };
        self.AddRef();
        *out = self.vtables.as_ptr().add(slot).cast_mut().cast();
        S_OK
    }
    fn AddRef(&self) -> u32 {
        self.refs.fetch_add(1, SeqCst) + 1
    }
    unsafe fn Release(this: *mut Self) -> u32 {
        let left = (*this).refs.fetch_sub(1, SeqCst) - 1;
        if left == 0 {
            drop(Box::from_raw(this));
        }
        left
    }
    fn is_reference_count_one(&self) -> bool {
        self.refs.load(SeqCst) == 1
    }
    unsafe fn GetTrustLevel(&self, _: *mut i32) -> HRESULT {
        E_NOINTERFACE
    }
    fn to_object(&self) -> ComObject<T>
    where
        T: ComObjectInner<Outer = Self>,
    {
        self.AddRef();
        unsafe { ComObject::from_raw(NonNull::from(self)) }
    }
}
