set -eu
lease=$1
pid=$2
url=$3
key="State:/Network/Service/$4/Proxies"
fresh() {
    /bin/kill -0 "$pid" 2>/dev/null || return 1
    modified=$(/usr/bin/stat -f %m "$lease" 2>/dev/null) || return 1
    now=$(/bin/date +%s) || return 1
    [ "$now" -ge "$modified" ] && [ "$((now - modified))" -lt 10 ]
}
fresh || exit 0
if /usr/sbin/scutil --proxy | /usr/bin/grep -Eq '^  (HTTP|HTTPS|SOCKS|ProxyAutoConfig|ProxyAutoDiscovery)Enable : 1$'; then
    exit 2
fi
{
    revision=1
    /usr/bin/printf '%s\n' 'd.init' 'd.add ProxyAutoConfigEnable # 1' "d.add ProxyAutoConfigURLString $url?v=1" 'd.add SupplementalMatchDomains * ""' "add $key temporary"
    while fresh; do
        next=$(/bin/cat "$lease.revision" 2>/dev/null) || break
        case "$next" in
            ''|*[!0-9]*) break ;;
        esac
        if [ "$revision" != "$next" ]; then
            /usr/bin/printf '%s\n' "d.add ProxyAutoConfigURLString $url?v=$next" "set $key"
            revision=$next
        fi
        /bin/sleep 1
    done
    /usr/bin/printf '%s\n' quit
} | /usr/sbin/scutil
