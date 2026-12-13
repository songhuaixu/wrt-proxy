use super::*;

#[test]
fn conclusions_preserve_the_fault_boundary_precedence() {
    for (gateway, public, local, direct, https, expected) in [
        (Some(false), false, false, true, true, "LOCAL_DNS"),
        (None, false, true, false, true, "ROUTER_OK"),
        (None, false, true, false, false, "NO_DEFAULT_ROUTE"),
        (Some(false), false, true, false, false, "WAN_GATEWAY"),
        (Some(true), false, false, false, false, "WAN_UPSTREAM"),
        (Some(true), true, false, false, false, "DNS_UPSTREAM"),
        (Some(true), true, true, false, false, "ROUTER_HTTPS"),
    ] {
        let probes = Probes {
            gateway_ok: gateway,
            public_ipv4: public,
            local_dns: local,
            direct_dns: direct,
            https_ok: https,
        };
        assert_eq!(probes.conclusion().0, expected);
    }
}

#[test]
fn only_an_ipv4_gateway_can_be_passed_to_the_probe() {
    assert_eq!(
        first_gateway("default via 192.0.2.1 dev wan\ndefault via 198.51.100.1 dev backup\n"),
        Some(Ipv4Addr::new(192, 0, 2, 1))
    );
    for route in [
        "",
        "default dev wan",
        "default via -f",
        "default via 256.0.0.1",
    ] {
        assert!(first_gateway(route).is_none(), "{route}");
    }
}
