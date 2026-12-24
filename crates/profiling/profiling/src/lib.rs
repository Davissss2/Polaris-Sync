pub use ::profiling_procmacros::function;

#[cfg(feature = "profile-with-puffin")]
#[macro_export]
macro_rules! scope {
	($name:expr) => {
		puffin::profile_scope!($name);
	};
	($name:expr, $data:expr) => {
		puffin::profile_scope!($name, $data);
	};
}

#[cfg(not(feature = "profile-with-puffin"))]
#[macro_export]
macro_rules! scope {
	($name:expr) => {};
	($name:expr, $data:expr) => {};
}

#[cfg(feature = "profile-with-puffin")]
#[macro_export]
macro_rules! start_frame {
	() => {
		puffin::GlobalProfiler::lock().new_frame();
	};
}

#[cfg(not(feature = "profile-with-puffin"))]
#[macro_export]
macro_rules! start_frame {
	() => {};
}
