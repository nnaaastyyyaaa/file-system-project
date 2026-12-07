use std::io;

#[derive(Debug, PartialEq)]
#[non_exhaustive]
pub enum FsError{
    EEXIST,
    ENOENT,
    EACCES,
    EISDIR,
    ENOSPC, 
    EFBIG,
    ENOTDIR,
    ENOTEMPTY,
    ENOMEM,
    EPERM,
    EINVAL,
    ELOOP,
    ENAMETOOLONG,
    EROFS,
    FAULTYCRASH,
    CORRUPT,
    TXFULL,
    TXACTIVE,
    NOTX, 
    Io(io::ErrorKind),
}

pub type Result<T> = std::result::Result<T, FsError>;

impl From<io::Error> for FsError {
    fn from(e: io::Error) -> Self{
        FsError::Io(e.kind())
    }
}