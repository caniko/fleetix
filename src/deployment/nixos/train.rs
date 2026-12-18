//! Stable dependency waves for batched activation. The caller supplies routing policy.
/// Only independent clients can activate in parallel. A provider must wait for
/// its dependents even if it is not classified as a server.
pub fn activation_waves<G>(
    mut groups: Vec<G>,
    local: &str,
    host: impl Fn(&G) -> &str,
    is_server: impl Fn(&str) -> bool,
    provides: impl Fn(&str, &str) -> bool,
) -> (Vec<G>, Vec<G>) {
    groups.sort_by_cached_key(|group| (host(group) == local, is_server(host(group))));
    let mut clients = Vec::new();
    let mut serial = Vec::new();
    while !groups.is_empty() {
        // Stable input order breaks mutual routes. A one-way provider follows its dependent.
        let i = groups
            .iter()
            .position(|g| {
                host(g) != local
                    && !groups.iter().any(|d| {
                        host(d) != local
                            && provides(host(g), host(d))
                            && !provides(host(d), host(g))
                    })
            })
            .unwrap_or(0);
        let group = groups.remove(i);
        let name = host(&group);
        if name == local
            || is_server(name)
            || clients
                .iter()
                .chain(&serial)
                .any(|d| provides(name, host(d)))
            || clients.iter().any(|d| provides(host(d), name))
        {
            serial.push(group);
        } else {
            clients.push(group);
        }
    }
    (clients, serial)
}

#[derive(Default)]
pub struct SerialDependencies {
    pub earlier: Vec<usize>,
    pub prepares: Vec<usize>,
}

/// Without topology data, all pairs wait for preparation and serialize conservatively.
pub fn serial_dependencies<G>(
    serial: &[G],
    host: impl Fn(&G) -> &str,
    provides: impl Fn(&str, &str) -> Option<bool>,
) -> Vec<SerialDependencies> {
    let mut deps: Vec<_> = serial
        .iter()
        .map(|_| SerialDependencies::default())
        .collect();
    for (i, first) in serial.iter().enumerate() {
        for (j, second) in serial.iter().enumerate().skip(i + 1) {
            let (a, b) = (host(first), host(second));
            let waits = provides(a, b).unwrap_or(true);
            if waits {
                deps[i].prepares.push(j);
            }
            if waits || a == b || provides(b, a) == Some(true) {
                deps[j].earlier.push(i);
            }
        }
    }
    deps
}
