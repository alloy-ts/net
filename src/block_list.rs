//! `net.BlockList` + `net.SocketAddress`, Node.js `node:net` shape.
//!
//! Pure value logic over `std::net::IpAddr`: no platform deps, so the
//! core compiles on wasm32; the N-API class surface is cfg'd to native.
//! Rules block inbound/outbound access to addresses, ranges, subnets.
//! IPv4-mapped IPv6 (`::ffff:a.b.c.d`) matches IPv4 rules and vice
//! versa, matching Node's `check()` behaviour.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, RwLock};

#[cfg(not(target_arch = "wasm32"))]
use napi::bindgen_prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use napi_derive::napi;

/// CIDRs for private, loopback and link-local ranges (Node
/// `BlockList.PRIVATE_RANGES`). Parity only — NOT an SSRF guard;
/// use `NON_PUBLIC_RANGES` / `is_global_unicast` for that.
pub const PRIVATE_RANGES: [&str; 8] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "127.0.0.0/8",
    "::1/128",
    "169.254.0.0/16",
    "fe80::/10",
    "fc00::/7",
];

/// Extended deny set for SSRF policy: every non-global-unicast range.
/// Separate from Node-parity `PRIVATE_RANGES`.
pub const NON_PUBLIC_RANGES: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.0.2.0/24",
    "192.88.99.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "198.51.100.0/24",
    "203.0.113.0/24",
    "224.0.0.0/4",
    "240.0.0.0/4",
    "255.255.255.255/32",
    // No "::ffff:0:0/96" blanket entry: mapped addresses are judged
    // by their embedded IPv4 (see is_global_unicast), so listing it
    // would block ::ffff:8.8.8.8. "::/96" is the deprecated
    // IPv4-compatible prefix (::127.0.0.1) and IS blanket-denied.
    "::/96",
    "::/128",
    "::1/128",
    "64:ff9b::/96",
    "64:ff9b:1::/48",
    "100::/64",
    "100:0:0:1::/64",
    "2001::/32",
    "2001:2::/48",
    "2001:10::/28",
    "2001:20::/28",
    "2001:30::/28",
    "2001:db8::/32",
    "2002::/16",
    "3fff::/20",
    "5f00::/16",
    "fc00::/7",
    "fe80::/10",
    "fec0::/10",
    "ff00::/8",
];

/// True only for globally routable unicast. IPv4-mapped IPv6 is
/// judged by its embedded IPv4 address. Translation/encapsulation
/// prefixes that embed an IPv4 address — NAT64 well-known
/// `64:ff9b::/96`, NAT64 local-use `64:ff9b:1::/48` (RFC 8215) and
/// 6to4 `2002::/16` — are excluded outright, whatever IPv4 they
/// embed: a gateway would translate e.g. `64:ff9b::7f00:1` to
/// 127.0.0.1, so recursing on the embedded address (or trusting the
/// IANA "globally reachable" flag on the prefix) is an SSRF bypass.
/// This is explicit code, not only `NON_PUBLIC_RANGES` membership,
/// so editing that list cannot reopen the hole.
pub fn is_global_unicast(ip: IpAddr) -> bool {
    if let IpAddr::V6(v6) = ip {
        let s = v6.segments();
        let nat64_well_known = s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0];
        let nat64_local_use = s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001;
        let six_to_four = s[0] == 0x2002;
        if nat64_well_known || nat64_local_use || six_to_four {
            return false;
        }
    }
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    !NON_PUBLIC_RANGES.iter().any(|cidr| {
        let (addr, prefix) = cidr.split_once('/').unwrap();
        let net: IpAddr = addr.parse().unwrap();
        Rule::Subnet(net, prefix.parse().unwrap()).matches(ip)
    })
}

fn family_of(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(_) => "ipv4",
        IpAddr::V6(_) => "ipv6",
    }
}

/// Strip a valid IPv6 zone id (`%eth0`), rejecting trailing junk:
/// zone must be non-empty interface-name characters only, so
/// `fe80::1%eth0:1234` is invalid, not `fe80::1` port 0.
fn strip_zone(address: &str) -> Option<&str> {
    match address.split_once('%') {
        None => Some(address),
        Some((addr, zone))
            if !zone.is_empty()
                && zone
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) =>
        {
            Some(addr)
        }
        Some(_) => None,
    }
}

fn parse_typed(address: &str, ty: Option<&str>) -> std::result::Result<IpAddr, String> {
    let ty = ty.unwrap_or("ipv4");
    if ty != "ipv4" && ty != "ipv6" {
        return Err(format!("The property 'type' is invalid. Received '{ty}'"));
    }
    // Node accepts and drops an IPv6 zone id (`fe80::1%eth0`
    // normalizes to `fe80::1`); IPv4 with a zone stays invalid.
    let address = if ty == "ipv6" {
        strip_zone(address).ok_or_else(|| "Invalid socket address".to_string())?
    } else {
        address
    };
    let ip: IpAddr = address
        .parse()
        .map_err(|_| "Invalid socket address".to_string())?;
    if family_of(ip) != ty {
        return Err("Invalid socket address".to_string());
    }
    Ok(ip)
}

/// A socket address value: IP + port (+ IPv6 flow label).
#[cfg_attr(not(target_arch = "wasm32"), napi(namespace = "net"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketAddress {
    ip: IpAddr,
    port: u16,
    flowlabel: u32,
}

impl SocketAddress {
    pub fn new(ip: IpAddr, port: u16, flowlabel: u32) -> Self {
        Self {
            ip,
            port,
            flowlabel: if ip.is_ipv6() {
                flowlabel & 0x000f_ffff
            } else {
                0
            },
        }
    }

    pub fn ip(&self) -> IpAddr {
        self.ip
    }

    /// Parse `1.2.3.4`, `1.2.3.4:1234`, `[1::1]:1234`, `::1`.
    pub fn parse(input: &str) -> Option<Self> {
        if let Some(rest) = input.strip_prefix('[') {
            let (addr, tail) = rest.split_once(']')?;
            let ip: Ipv6Addr = strip_zone(addr)?.parse().ok()?;
            let port = match tail {
                "" => 0,
                _ => tail.strip_prefix(':')?.parse().ok()?,
            };
            return Some(Self::new(IpAddr::V6(ip), port, 0));
        }
        if let Ok(ip) = input.parse::<IpAddr>() {
            return Some(Self::new(ip, 0, 0));
        }
        if input.contains(':')
            && input.contains('%')
            && let Some(addr) = strip_zone(input)
            && let Ok(ip) = addr.parse::<Ipv6Addr>()
        {
            return Some(Self::new(IpAddr::V6(ip), 0, 0));
        }
        let (addr, port) = input.rsplit_once(':')?;
        let ip: Ipv4Addr = addr.parse().ok()?;
        Some(Self::new(IpAddr::V4(ip), port.parse().ok()?, 0))
    }
}

/// Options for `new SocketAddress([options])`.
#[cfg(not(target_arch = "wasm32"))]
#[napi(object, namespace = "net")]
#[derive(Default)]
pub struct SocketAddressOptions {
    pub address: Option<String>,
    pub family: Option<String>,
    pub flowlabel: Option<u32>,
    pub port: Option<u32>,
}

#[cfg(not(target_arch = "wasm32"))]
#[napi(namespace = "net")]
impl SocketAddress {
    #[napi(constructor)]
    pub fn napi_new(options: Option<SocketAddressOptions>) -> napi::Result<Self> {
        let options = options.unwrap_or_default();
        let family = options.family.as_deref().unwrap_or("ipv4");
        if family != "ipv4" && family != "ipv6" {
            return Err(napi::Error::from_reason(format!(
                "The property 'options.family' is invalid. Received '{family}'"
            )));
        }
        let port = options.port.unwrap_or(0);
        if port >= 65536 {
            return Err(napi::Error::from_reason(format!(
                "options.port should be >= 0 and < 65536. Received type number ({port})."
            )));
        }
        let default = if family == "ipv6" { "::" } else { "127.0.0.1" };
        let ip = parse_typed(options.address.as_deref().unwrap_or(default), Some(family))
            .map_err(napi::Error::from_reason)?;
        Ok(Self::new(ip, port as u16, options.flowlabel.unwrap_or(0)))
    }

    #[napi(getter)]
    pub fn address(&self) -> String {
        self.ip.to_string()
    }

    #[napi(getter)]
    pub fn family(&self) -> String {
        family_of(self.ip).to_string()
    }

    #[napi(getter)]
    pub fn flowlabel(&self) -> u32 {
        self.flowlabel
    }

    #[napi(getter)]
    pub fn port(&self) -> u16 {
        self.port
    }

    #[napi(js_name = "parse")]
    pub fn napi_parse(input: String) -> Either<SocketAddress, ()> {
        // Node returns undefined (not null) on failure.
        match Self::parse(&input) {
            Some(address) => Either::A(address),
            None => Either::B(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Address(IpAddr),
    Range(IpAddr, IpAddr),
    Subnet(IpAddr, u8),
}

impl Rule {
    fn describe(&self) -> String {
        match self {
            Rule::Address(ip) => format!(
                "Address: {} {ip}",
                if ip.is_ipv4() { "IPv4" } else { "IPv6" }
            ),
            Rule::Range(start, end) => format!(
                "Range: {} {start}-{end}",
                if start.is_ipv4() { "IPv4" } else { "IPv6" }
            ),
            Rule::Subnet(net, prefix) => format!(
                "Subnet: {} {net}/{prefix}",
                if net.is_ipv4() { "IPv4" } else { "IPv6" }
            ),
        }
    }

    fn matches(&self, ip: IpAddr) -> bool {
        match *self {
            Rule::Address(rule) => rule == ip,
            Rule::Range(start, end) => {
                family_of(start) == family_of(ip) && start <= ip && ip <= end
            }
            Rule::Subnet(net, prefix) => match (net, ip) {
                (IpAddr::V4(net), IpAddr::V4(ip)) => {
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u32::MAX << (32 - prefix)
                    };
                    u32::from(net) & mask == u32::from(ip) & mask
                }
                (IpAddr::V6(net), IpAddr::V6(ip)) => {
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u128::MAX << (128 - prefix)
                    };
                    u128::from(net) & mask == u128::from(ip) & mask
                }
                _ => false,
            },
        }
    }
}

/// Rules disabling access to IP addresses, ranges or subnets.
/// Clone shares the same rule set (Socket holds a clone).
#[cfg_attr(not(target_arch = "wasm32"), napi(namespace = "net"))]
#[derive(Clone, Default)]
pub struct BlockList {
    rules: Arc<RwLock<Vec<Rule>>>,
}

/// Canonical identity of an address for rule dedupe/removal:
/// IPv4-mapped IPv6 collapses to its embedded IPv4, so
/// `::ffff:1.2.3.4` and `1.2.3.4` are the same rule however spelled.
/// (Deliberate divergence from Node, where removal is spelling-exact
/// while `check()` matches both ways — that split makes a rule
/// unremovable by a spelling `check()` accepts.)
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// Canonical identity of a rule: mapped addresses collapse to IPv4;
/// a mapped subnet with prefix >= 96 is the IPv4 subnet prefix-96
/// (`::ffff:10.0.0.0/104` == `10.0.0.0/8`). First spelling added is
/// kept for `rules`/`toJSON` output.
fn canonical_rule(rule: Rule) -> Rule {
    match rule {
        Rule::Address(ip) => Rule::Address(canonical_ip(ip)),
        Rule::Range(start, end) => Rule::Range(canonical_ip(start), canonical_ip(end)),
        Rule::Subnet(net, prefix) => match net {
            IpAddr::V6(v6) if prefix >= 96 => match v6.to_ipv4_mapped() {
                Some(v4) => Rule::Subnet(IpAddr::V4(v4), prefix - 96),
                None => rule,
            },
            _ => rule,
        },
    }
}

impl BlockList {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&self, rule: Rule) {
        let mut rules = self.rules.write().unwrap();
        if !rules
            .iter()
            .any(|r| canonical_rule(*r) == canonical_rule(rule))
        {
            rules.push(rule);
        }
    }

    fn remove(&self, rule: Rule) {
        self.rules
            .write()
            .unwrap()
            .retain(|r| canonical_rule(*r) != canonical_rule(rule));
    }

    pub fn add_ip(&self, ip: IpAddr) {
        self.push(Rule::Address(ip));
    }

    pub fn add_range_ip(&self, start: IpAddr, end: IpAddr) -> std::result::Result<(), String> {
        if family_of(start) != family_of(end) {
            return Err("Invalid socket address".to_string());
        }
        if start > end {
            return Err("The argument 'start' must come before end.".to_string());
        }
        self.push(Rule::Range(start, end));
        Ok(())
    }

    pub fn add_subnet_ip(&self, net: IpAddr, prefix: u32) -> std::result::Result<(), String> {
        let max = if net.is_ipv4() { 32 } else { 128 };
        if prefix > max {
            return Err(format!(
                "The value of \"prefix\" is out of range. It must be >= 0 && <= {max}. Received {prefix}"
            ));
        }
        self.push(Rule::Subnet(net, prefix as u8));
        Ok(())
    }

    pub fn add_cidr_str(&self, cidr: &str) -> std::result::Result<(), String> {
        let (addr, prefix) = cidr.split_once('/').ok_or_else(|| {
            format!(
                "The argument 'cidr' must contain a prefix length (e.g. \"10.0.0.0/8\"). Received '{cidr}'"
            )
        })?;
        let addr = if addr.contains(':') {
            strip_zone(addr).ok_or_else(|| "Invalid socket address".to_string())?
        } else {
            addr
        };
        let ip: IpAddr = addr
            .parse()
            .map_err(|_| "Invalid socket address".to_string())?;
        let prefix: u32 = prefix
            .parse()
            .map_err(|_| "Invalid socket address".to_string())?;
        self.add_subnet_ip(ip, prefix)
    }

    /// True if `ip` matches any rule. IPv4-mapped IPv6 also checks
    /// the embedded IPv4 address, and vice versa.
    pub fn check_ip(&self, ip: IpAddr) -> bool {
        let mut candidates = vec![ip];
        match ip {
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    candidates.push(IpAddr::V4(v4));
                }
            }
            IpAddr::V4(v4) => candidates.push(IpAddr::V6(v4.to_ipv6_mapped())),
        }
        let rules = self.rules.read().unwrap();
        candidates
            .iter()
            .any(|candidate| rules.iter().any(|rule| rule.matches(*candidate)))
    }

    pub fn rule_strings(&self) -> Vec<String> {
        self.rules
            .read()
            .unwrap()
            .iter()
            .map(Rule::describe)
            .collect()
    }

    pub fn rule_count(&self) -> usize {
        self.rules.read().unwrap().len()
    }

    pub fn clear_rules(&self) {
        self.rules.write().unwrap().clear();
    }

    /// Replace rules from `rules`/`toJSON` string form, atomically:
    /// every entry is validated before any rule changes, so malformed
    /// input never clears an existing (security) rule set.
    pub fn from_rules(&self, values: &[String]) -> std::result::Result<(), String> {
        let mut parsed: Vec<Rule> = Vec::new();
        for value in values {
            let rule = Self::parse_rule_string(value)?;
            if !parsed
                .iter()
                .any(|r| canonical_rule(*r) == canonical_rule(rule))
            {
                parsed.push(rule);
            }
        }
        *self.rules.write().unwrap() = parsed;
        Ok(())
    }

    fn parse_rule_string(value: &str) -> std::result::Result<Rule, String> {
        if let Some(rest) = value.strip_prefix("Address: ") {
            let (family, addr) = rest.split_once(' ').ok_or("bad rule")?;
            Ok(Rule::Address(parse_typed(
                addr,
                Some(&family.to_lowercase()),
            )?))
        } else if let Some(rest) = value.strip_prefix("Subnet: ") {
            let (_family, cidr) = rest.split_once(' ').ok_or("bad rule")?;
            let (addr, prefix) = cidr.split_once('/').ok_or("bad rule")?;
            let ip: IpAddr = addr.parse().map_err(|_| "Invalid socket address")?;
            let prefix: u32 = prefix.parse().map_err(|_| "Invalid socket address")?;
            let max = if ip.is_ipv4() { 32 } else { 128 };
            if prefix > max {
                return Err("prefix out of range".to_string());
            }
            Ok(Rule::Subnet(ip, prefix as u8))
        } else if let Some(rest) = value.strip_prefix("Range: ") {
            let (family, range) = rest.split_once(' ').ok_or("bad rule")?;
            let ty = family.to_lowercase();
            for (i, _) in range.match_indices('-') {
                if let (Ok(start), Ok(end)) = (
                    parse_typed(&range[..i], Some(&ty)),
                    parse_typed(&range[i + 1..], Some(&ty)),
                ) {
                    if start > end {
                        return Err("The argument 'start' must come before end.".into());
                    }
                    return Ok(Rule::Range(start, end));
                }
            }
            Err("bad rule".to_string())
        } else {
            Err(format!("Invalid blockList rule: {value}"))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
type AddressArg<'a> = Either<String, &'a SocketAddress>;

#[cfg(not(target_arch = "wasm32"))]
fn resolve(arg: AddressArg<'_>, ty: Option<String>) -> napi::Result<IpAddr> {
    match arg {
        Either::A(address) => {
            parse_typed(&address, ty.as_deref()).map_err(napi::Error::from_reason)
        }
        // Node ignores `type` when a SocketAddress is passed.
        Either::B(address) => Ok(address.ip()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[napi(namespace = "net")]
impl BlockList {
    #[napi(constructor)]
    pub fn napi_new() -> Self {
        Self::new()
    }

    #[napi(getter, js_name = "PRIVATE_RANGES")]
    pub fn private_ranges() -> Vec<String> {
        PRIVATE_RANGES.iter().map(|s| s.to_string()).collect()
    }

    #[napi(getter, js_name = "NON_PUBLIC_RANGES")]
    pub fn non_public_ranges() -> Vec<String> {
        NON_PUBLIC_RANGES.iter().map(|s| s.to_string()).collect()
    }

    #[napi(js_name = "isBlockList")]
    pub fn is_block_list(value: Unknown<'_>) -> bool {
        // SAFETY: cast validates the value is a BlockList instance
        // before yielding the reference; mismatch returns Err.
        unsafe { value.cast::<ClassInstance<BlockList>>() }.is_ok()
    }

    #[napi]
    pub fn add_address(&self, address: AddressArg<'_>, ty: Option<String>) -> napi::Result<()> {
        self.add_ip(resolve(address, ty)?);
        Ok(())
    }

    #[napi]
    pub fn add_addresses(
        &self,
        addresses: Vec<Unknown<'_>>,
        ty: Option<String>,
    ) -> napi::Result<()> {
        for address in addresses {
            // SAFETY: cast validates instance type; mismatch is Err.
            let ip = if let Ok(address) = unsafe { address.cast::<ClassInstance<SocketAddress>>() }
            {
                address.ip()
            } else {
                let address: String = address.coerce_to_string()?.into_utf8()?.into_owned()?;
                parse_typed(&address, ty.as_deref()).map_err(napi::Error::from_reason)?
            };
            self.add_ip(ip);
        }
        Ok(())
    }

    #[napi]
    pub fn add_range(
        &self,
        start: AddressArg<'_>,
        end: AddressArg<'_>,
        ty: Option<String>,
    ) -> napi::Result<()> {
        let start = resolve(start, ty.clone())?;
        let end = resolve(end, ty)?;
        self.add_range_ip(start, end)
            .map_err(napi::Error::from_reason)
    }

    #[napi]
    pub fn add_subnet(
        &self,
        net: AddressArg<'_>,
        prefix: u32,
        ty: Option<String>,
    ) -> napi::Result<()> {
        let net = resolve(net, ty)?;
        self.add_subnet_ip(net, prefix)
            .map_err(napi::Error::from_reason)
    }

    #[napi(js_name = "addCIDR")]
    pub fn add_cidr(&self, cidr: String) -> napi::Result<()> {
        self.add_cidr_str(&cidr).map_err(napi::Error::from_reason)
    }

    #[napi(js_name = "addCIDRs")]
    pub fn add_cidrs(&self, cidrs: Vec<String>) -> napi::Result<()> {
        // Validate all before mutating: no partial security policy.
        let probe = BlockList::new();
        for cidr in &cidrs {
            probe.add_cidr_str(cidr).map_err(napi::Error::from_reason)?;
        }
        for cidr in &cidrs {
            self.add_cidr_str(cidr).map_err(napi::Error::from_reason)?;
        }
        Ok(())
    }

    #[napi]
    pub fn check(&self, address: AddressArg<'_>, ty: Option<String>) -> bool {
        // Node returns false for an unparseable/mismatched address.
        match resolve(address, ty) {
            Ok(ip) => self.check_ip(ip),
            Err(_) => false,
        }
    }

    #[napi]
    pub fn clear(&self) {
        self.clear_rules();
    }

    #[napi]
    pub fn remove_address(&self, address: AddressArg<'_>, ty: Option<String>) -> napi::Result<()> {
        self.remove(Rule::Address(resolve(address, ty)?));
        Ok(())
    }

    #[napi]
    pub fn remove_range(
        &self,
        start: AddressArg<'_>,
        end: AddressArg<'_>,
        ty: Option<String>,
    ) -> napi::Result<()> {
        let start = resolve(start, ty.clone())?;
        let end = resolve(end, ty)?;
        self.remove(Rule::Range(start, end));
        Ok(())
    }

    #[napi]
    pub fn remove_subnet(
        &self,
        net: AddressArg<'_>,
        prefix: u32,
        ty: Option<String>,
    ) -> napi::Result<()> {
        let net = resolve(net, ty)?;
        if prefix <= u8::MAX as u32 {
            self.remove(Rule::Subnet(net, prefix as u8));
        }
        Ok(())
    }

    #[napi(js_name = "removeCIDR")]
    pub fn remove_cidr(&self, cidr: String) -> napi::Result<()> {
        if let Some((addr, prefix)) = cidr.split_once('/')
            && let (Ok(ip), Ok(prefix)) = (addr.parse::<IpAddr>(), prefix.parse::<u32>())
            && prefix <= u8::MAX as u32
        {
            self.remove(Rule::Subnet(ip, prefix as u8));
        }
        Ok(())
    }

    #[napi(getter, js_name = "rules")]
    pub fn napi_rules(&self) -> Vec<String> {
        self.rule_strings()
    }

    #[napi(getter, js_name = "size")]
    pub fn napi_size(&self) -> u32 {
        self.rule_count() as u32
    }

    #[napi(js_name = "toJSON")]
    pub fn to_json(&self) -> Vec<String> {
        self.rule_strings()
    }

    #[napi(js_name = "fromJSON")]
    pub fn from_json(&self, value: Either<Vec<String>, String>) -> napi::Result<()> {
        let values: Vec<String> = match value {
            Either::A(values) => values,
            Either::B(json) => serde_json::from_str(&json)
                .map_err(|e| napi::Error::from_reason(format!("Invalid blockList JSON: {e}")))?,
        };
        self.from_rules(&values).map_err(napi::Error::from_reason)
    }
}

/// SSRF predicate: globally routable unicast only. Accepts string
/// or SocketAddress; unparseable input is false (fail closed).
#[cfg(not(target_arch = "wasm32"))]
#[napi(namespace = "net", js_name = "isGlobalUnicast")]
pub fn napi_is_global_unicast(address: AddressArg<'_>) -> bool {
    match address {
        Either::A(address) => address
            .parse::<IpAddr>()
            .map(is_global_unicast)
            .unwrap_or(false),
        Either::B(address) => is_global_unicast(address.ip()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn address_range_subnet_check() {
        let list = BlockList::new();
        list.add_ip(ip("123.123.123.123"));
        list.add_range_ip(ip("10.0.0.1"), ip("10.0.0.10")).unwrap();
        list.add_subnet_ip(ip("8592:757c:efae:4e45::"), 64).unwrap();
        assert!(list.check_ip(ip("123.123.123.123")));
        assert!(list.check_ip(ip("10.0.0.3")));
        assert!(!list.check_ip(ip("10.0.0.11")));
        assert!(list.check_ip(ip("8592:757c:efae:4e45::1")));
        assert!(!list.check_ip(ip("222.111.111.222")));
        assert_eq!(list.rule_count(), 3);
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_both_ways() {
        let list = BlockList::new();
        list.add_ip(ip("123.123.123.123"));
        assert!(list.check_ip(ip("::ffff:7b7b:7b7b")));
        assert!(list.check_ip(ip("::ffff:123.123.123.123")));
        let list = BlockList::new();
        list.add_subnet_ip(ip("::ffff:10.0.0.0"), 104).unwrap();
        assert!(list.check_ip(ip("10.1.2.3")));
        assert!(!list.check_ip(ip("11.1.2.3")));
    }

    #[test]
    fn cidr_private_ranges_and_json_round_trip() {
        let list = BlockList::new();
        for cidr in PRIVATE_RANGES {
            list.add_cidr_str(cidr).unwrap();
        }
        assert!(list.check_ip(ip("10.0.0.1")));
        assert!(list.check_ip(ip("127.0.0.1")));
        assert!(list.check_ip(ip("::1")));
        assert!(list.check_ip(ip("fe80::1")));
        assert!(!list.check_ip(ip("8.8.8.8")));
        let restored = BlockList::new();
        restored.from_rules(&list.rule_strings()).unwrap();
        assert_eq!(restored.rule_count(), list.rule_count());
        assert!(restored.check_ip(ip("192.168.1.1")));
    }

    #[test]
    fn validation_and_removal() {
        let list = BlockList::new();
        assert!(list.add_range_ip(ip("10.0.0.10"), ip("10.0.0.1")).is_err());
        assert!(list.add_subnet_ip(ip("10.0.0.0"), 33).is_err());
        assert!(list.add_cidr_str("10.0.0.0").is_err());
        assert!(parse_typed("::1", None).is_err());
        // IPv6 zone ids are accepted and dropped, as in Node.
        assert_eq!(
            parse_typed("fe80::1%eth0", Some("ipv6")).unwrap(),
            ip("fe80::1")
        );
        assert!(parse_typed("1.2.3.4%eth0", Some("ipv4")).is_err());
        assert_eq!(
            SocketAddress::parse("fe80::1%eth0").unwrap().ip(),
            ip("fe80::1")
        );
        assert_eq!(
            SocketAddress::parse("[fe80::1%eth0]:1234").unwrap().ip(),
            ip("fe80::1")
        );
        // Trailing junk after the zone is rejected, not ignored.
        assert!(SocketAddress::parse("fe80::1%eth0:1234").is_none());
        assert!(SocketAddress::parse("[fe80::1%eth0:1234]:80").is_none());
        assert!(SocketAddress::parse("fe80::1%").is_none());
        assert!(parse_typed("fe80::1%eth0:1234", Some("ipv6")).is_err());
        assert!(list.add_cidr_str("fe80::%eth0:1234/10").is_err());
        list.add_ip(ip("10.0.0.5"));
        list.add_ip(ip("10.0.0.5"));
        assert_eq!(list.rule_count(), 1);
        list.remove(Rule::Address(ip("10.0.0.5")));
        assert_eq!(list.rule_count(), 0);
    }

    #[test]
    fn from_rules_malformed_keeps_existing() {
        let list = BlockList::new();
        list.add_ip(ip("10.0.0.5"));
        assert!(list.from_rules(&["bogus".to_string()]).is_err());
        assert!(list.check_ip(ip("10.0.0.5")));
        assert_eq!(list.rule_count(), 1);
    }

    #[test]
    fn non_public_and_global_unicast() {
        for blocked in [
            "0.0.0.1",
            "100.64.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "224.0.0.1",
            "::",
            "::127.0.0.1",
            "::a9fe:a9fe",
            "64:ff9b::a00:1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "100:0:0:1::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:30::1",
            "3fff::1",
            "5f00::1",
        ] {
            assert!(!is_global_unicast(ip(blocked)), "{blocked}");
        }
        assert!(is_global_unicast(ip("8.8.8.8")));
        assert!(is_global_unicast(ip("2606:4700:4700::1111")));
        assert!(is_global_unicast(ip("::ffff:8.8.8.8")));
    }

    #[test]
    fn global_unicast_excludes_nat64_and_6to4_embedded_ipv4() {
        // Embedded loopback/private must not pass via translation,
        // and even a public embedded IPv4 is excluded outright.
        for blocked in [
            "64:ff9b::7f00:1",    // NAT64 -> 127.0.0.1
            "64:ff9b::a00:1",     // NAT64 -> 10.0.0.1
            "64:ff9b::808:808",   // NAT64 -> 8.8.8.8, still excluded
            "64:ff9b:1::7f00:1",  // NAT64 local-use -> 127.0.0.1
            "64:ff9b:1::808:808", // local-use, public embedded
            "2002:7f00:1::",      // 6to4, 127.0.0.1 in bits 16-47
            "2002:808:808::",     // 6to4, public embedded
            "2002:a00:1::1",      // 6to4 -> 10.0.0.1
        ] {
            assert!(!is_global_unicast(ip(blocked)), "{blocked}");
        }
    }

    #[test]
    fn removal_accepts_mapped_and_ipv4_spellings() {
        // Added as mapped, removed as IPv4, and vice versa.
        let list = BlockList::new();
        list.add_ip(ip("::ffff:1.2.3.4"));
        list.add_ip(ip("1.2.3.4")); // canonical dedupe
        assert_eq!(list.rule_count(), 1);
        list.remove(Rule::Address(ip("1.2.3.4")));
        assert_eq!(list.rule_count(), 0);

        let list = BlockList::new();
        list.add_ip(ip("1.2.3.4"));
        list.remove(Rule::Address(ip("::ffff:1.2.3.4")));
        assert_eq!(list.rule_count(), 0);

        // Range and subnet/CIDR spellings canonicalise the same way.
        let list = BlockList::new();
        list.add_range_ip(ip("::ffff:10.0.0.1"), ip("::ffff:10.0.0.10"))
            .unwrap();
        list.remove(Rule::Range(ip("10.0.0.1"), ip("10.0.0.10")));
        assert_eq!(list.rule_count(), 0);

        let list = BlockList::new();
        list.add_cidr_str("::ffff:10.0.0.0/104").unwrap();
        list.remove(Rule::Subnet(ip("10.0.0.0"), 8));
        assert_eq!(list.rule_count(), 0);

        let list = BlockList::new();
        list.add_cidr_str("10.0.0.0/8").unwrap();
        list.remove(Rule::Subnet(ip("::ffff:10.0.0.0"), 104));
        assert_eq!(list.rule_count(), 0);
    }

    #[test]
    fn socket_address_parse() {
        let parsed = SocketAddress::parse("1.2.3.4:1234").unwrap();
        assert_eq!(parsed.ip(), ip("1.2.3.4"));
        assert_eq!(parsed.port, 1234);
        let parsed = SocketAddress::parse("[1::1]:1234").unwrap();
        assert_eq!(parsed.ip(), ip("1::1"));
        assert_eq!(parsed.port, 1234);
        assert_eq!(SocketAddress::parse("::1").unwrap().port, 0);
        assert!(SocketAddress::parse("bogus").is_none());
        assert!(SocketAddress::parse("1.2.3.4:99999").is_none());
    }
}
