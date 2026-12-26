//! What `mur pty` input means, shared by everything that has to agree on it:
//! the tier classifier, the approval card and the process that holds the
//! terminal. A key or word only one of them knew would be judged as one thing
//! and typed as another.

pub mod input;
pub mod keys;
pub mod name;
