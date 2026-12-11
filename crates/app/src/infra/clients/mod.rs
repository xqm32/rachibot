//! External service REST/`SigV4` adapters (`S3`, `Memos`, `Cards`, `Aliyun`).

pub mod aliyun;
pub mod cards;
pub mod memos;
pub mod s3;

pub use aliyun::AliyunCredentials;
pub use cards::{CardRenderOutput, CardRenderer};
pub use memos::MemosClient;
pub use s3::{ObjectInfo, S3Client};
