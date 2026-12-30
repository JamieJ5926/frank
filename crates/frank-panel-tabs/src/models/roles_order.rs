//! The order the Models tab draws the role rows in. Lifts old Frank `ui/tabs/models_roles_order.rs`:
//! the roles a seat names come first, then every other `modelRoles` key, each group by name, so a
//! role the operator just added never hides among the shipped ones.

use std::collections::BTreeSet;

/// The role names in draw order: the roles the seats name first, then the rest of `roles`, each
/// group sorted by name and each name once.
pub fn ordered<'a, I>(seats: I, roles: &'a [String]) -> Vec<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let seat_roles: BTreeSet<&str> = seats.into_iter().filter(|seat| !seat.is_empty()).collect();
    let mut order: Vec<&str> = seat_roles.iter().copied().collect();
    let mut rest: Vec<&str> = roles.iter().map(String::as_str).collect();
    rest.sort_unstable();
    order.extend(rest);
    let mut seen = BTreeSet::new();
    order.retain(|role| seen.insert(*role));
    order
}
