#!/bin/sh /etc/rc.common
# wrt-proxy-wecom managed
START=99
STOP=08
USE_PROCD=1

start_service() {
    procd_open_instance
    procd_set_param command /usr/sbin/wrt-proxy wecom run
    procd_set_param respawn 3600 15 0
    # Give an interrupted subscription transaction time to restore the old configuration.
    procd_set_param term_timeout 180
    procd_set_param limits core="0"
    procd_set_param stdout 1
    procd_set_param stderr 1
    procd_close_instance
}
