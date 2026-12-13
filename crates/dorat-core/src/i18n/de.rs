use super::StrKey;

pub const fn lookup(key: StrKey) -> &'static str {
    super::en::lookup(key)
}
