use std::borrow::Cow;

pub fn mask_account_email(account: &str) -> Cow<'_, str> {
    let Some((local, domain)) = account.split_once('@') else {
        return Cow::Borrowed(account);
    };
    let mut chars = local.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
        return Cow::Borrowed(account);
    };
    let hidden = chars.count();
    if hidden == 0 {
        return Cow::Borrowed(account);
    }
    let mut masked = String::with_capacity(account.len());
    masked.push(first);
    masked.extend(std::iter::repeat_n('*', hidden));
    masked.push(last);
    masked.push('@');
    masked.push_str(domain);
    Cow::Owned(masked)
}
