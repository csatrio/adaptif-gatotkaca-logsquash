//! One body, two functions: [`io_impl!`] expands functions that do file I/O into a blocking version for a
//! [`FileSystem`](crate::fs::FileSystem) and an `async` version for an [`AsyncFileSystem`](crate::fs::AsyncFileSystem).
//!
//! Inside such a body two macros mark what differs:
//!
//! - `aw!(call)` is `call` in the blocking version and `call.await` in the async one. It goes around every call of a
//!   file system method and of another function made by `io_impl!`.
//! - `enter!(gate)` enters a [`Gate`](crate::gate::Gate): `gate.enter()` (parks the thread) or
//!   `gate.enter_async().await`.
//!
//! Everything else is the same text, type-checked twice. A forgotten `aw!` does not compile in the async version (a
//! future is not the value), and a needless one does not compile either (the value is not a future). The one place
//! where the types do not tell is a result that is thrown away: `let _ = self.fs.remove_file(path);` would compile and
//! remove nothing in the async version. `clippy::let_underscore_future` refuses it there, and the gate runs clippy with
//! warnings as errors.
//!
//! The dispatch is static: no `dyn`, no boxed future. The two versions of a function have the same name, and a type
//! could implement both file system traits, so the two cannot both be inherent methods of one type. There are two
//! forms:
//!
//! ```text
//! io_impl! {
//! impl<F> Shared<F>, async trait SharedAsync {        // methods of a type of this crate
//!     fn finish(&self, frozen: &Frozen) -> Result<()> { .. aw!(self.fs.rename(&tmp, &path))?; .. }
//! }
//! }
//! ```
//! makes `impl<F: FileSystem> Shared<F> { fn finish .. }` and a trait `SharedAsync<F: AsyncFileSystem>` with
//! `async fn finish`, implemented for `Shared<F>`. A call `shared.finish(..)` finds the inherent method when `F` is a
//! blocking file system and the trait method when it is an asynchronous one (the inherent one does not apply then).
//! Name the type's parameter in a path call (`SegmentReader::<F>::open(..)`, or `Self::`): with the parameter left to
//! inference the compiler picks the inherent function before it knows `F`.
//!
//! ```text
//! io_impl! {
//! impl<F> F, pub(crate) trait FsExt, async trait AsyncFsExt {     // methods of the file system itself
//!     fn exists(&self, path: &Path) -> Result<bool> { Ok(aw!(self.stat(path))?.is_some()) }
//! }
//! }
//! ```
//! makes a trait `FsExt` implemented for every `F: FileSystem` and a trait `AsyncFsExt` implemented for every
//! `F: AsyncFileSystem`; in the signatures the file system is `Self`.
//!
//! Rules for a body: no closure contains an `aw!` (a closure is not async: write a loop or a helper function); no lock
//! guard lives across an `aw!` (`clippy::await_holding_lock` is denied in `lib.rs`); a function has the form
//! `[attributes] [pub] fn name[<T, ..>](arguments) [-> type] { body }` (type parameters without bounds: use
//! `impl Trait` arguments). The bodies sit at the indentation of an ordinary `impl` block: rustfmt does not touch what
//! is inside a macro call.

/// `aw!` of a blocking body: the call itself.
macro_rules! aw_sync {
    ($call:expr) => {
        $call
    };
}

/// `aw!` of an async body: the call, awaited.
macro_rules! aw_async {
    ($call:expr) => {
        $call.await
    };
}

/// `enter!` of a blocking body.
macro_rules! enter_sync {
    ($gate:expr) => {
        $gate.enter()
    };
}

/// `enter!` of an async body.
macro_rules! enter_async {
    ($gate:expr) => {
        $gate.enter_async().await
    };
}

/// See the [module documentation](self).
macro_rules! io_impl {
    // methods of a type of this crate: inherent for a blocking file system, a trait for an asynchronous one
    (
        impl<$f:ident> $ty:ty, async $tvis:vis trait $async_trait:ident {
            $(
                $(#[$meta:meta])*
                $vis:vis fn $name:ident $(<$($g:ident),*>)? ( $($args:tt)* ) $(-> $ret:ty)? { $($body:tt)* }
            )*
        }
    ) => {
        impl<$f: $crate::fs::FileSystem> $ty {
            $(
                $(#[$meta])*
                $vis fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)? {
                    #[allow(unused_imports)]
                    use $crate::maybe::{aw_sync as aw, enter_sync as enter};
                    $($body)*
                }
            )*
        }

        $tvis trait $async_trait<$f: $crate::fs::AsyncFileSystem>: Sized {
            $(
                $(#[$meta])*
                async fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)?;
            )*
        }

        impl<$f: $crate::fs::AsyncFileSystem> $async_trait<$f> for $ty {
            $(
                $(#[$meta])*
                async fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)? {
                    #[allow(unused_imports)]
                    use $crate::maybe::{aw_async as aw, enter_async as enter};
                    $($body)*
                }
            )*
        }
    };
    // methods of the file system itself: a trait for every blocking one, a trait for every asynchronous one
    (
        impl<$f:ident> $self_ty:ident, $tvis:vis trait $sync_trait:ident, async trait $async_trait:ident {
            $(
                $(#[$meta:meta])*
                fn $name:ident $(<$($g:ident),*>)? ( $($args:tt)* ) $(-> $ret:ty)? { $($body:tt)* }
            )*
        }
    ) => {
        $tvis trait $sync_trait: $crate::fs::FileSystem {
            $(
                $(#[$meta])*
                fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)?;
            )*
        }

        impl<$f: $crate::fs::FileSystem> $sync_trait for $self_ty {
            $(
                $(#[$meta])*
                fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)? {
                    #[allow(unused_imports)]
                    use $crate::maybe::{aw_sync as aw, enter_sync as enter};
                    $($body)*
                }
            )*
        }

        $tvis trait $async_trait: $crate::fs::AsyncFileSystem {
            $(
                $(#[$meta])*
                async fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)?;
            )*
        }

        impl<$f: $crate::fs::AsyncFileSystem> $async_trait for $self_ty {
            $(
                $(#[$meta])*
                async fn $name $(<$($g),*>)? ( $($args)* ) $(-> $ret)? {
                    #[allow(unused_imports)]
                    use $crate::maybe::{aw_async as aw, enter_async as enter};
                    $($body)*
                }
            )*
        }
    };
}

pub(crate) use {aw_async, aw_sync, enter_async, enter_sync, io_impl};
