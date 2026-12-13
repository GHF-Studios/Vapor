//! Vapor Core's facade over the small standalone-product path contract.

pub use vapor_product_layout::{
    ACTIVE_VERSION_FILE, APPLICATION_DIRECTORY, ProductLayoutError, RELEASES_DIRECTORY,
    StandaloneProductLayout, VaporRootLayout, VaporUserDataLayout, platform_ssh_access_root,
    state_root_for, user_data_root, vapor_root,
};
