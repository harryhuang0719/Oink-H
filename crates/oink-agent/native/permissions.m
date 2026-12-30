#import <Foundation/Foundation.h>
#import <Network/Network.h>
#import <arpa/inet.h>
#import <ifaddrs.h>
#import <net/if.h>
#import <unistd.h>

extern void oink_observe_local_network(int state); // DNS-SD: 1 granted, 2 denied
extern void oink_observe_local_path(uint8_t state); // 0 idle, 1 allowed, 2 blocked, 3 unconfirmed

static dispatch_queue_t permission_queue(void) {
    static dispatch_queue_t queue;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ queue = dispatch_queue_create("app.oink.permission.network", DISPATCH_QUEUE_SERIAL); });
    return queue;
}

// Only check an existing pairing's on-link address. Never select a loopback,
// point-to-point VPN, this computer, or a subnet's network/broadcast address.
static uint32_t select_peer(const uint32_t *addresses, size_t count) {
    struct ifaddrs *list = NULL;
    if (!count || getifaddrs(&list)) return 0;
    uint32_t selected = 0;
    for (size_t i = 0; i < count && !selected; i++) {
        uint32_t target = htonl(addresses[i]);
        for (struct ifaddrs *it = list; it; it = it->ifa_next) {
            if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET || !it->ifa_netmask) continue;
            uint32_t local = ((struct sockaddr_in *)it->ifa_addr)->sin_addr.s_addr;
            if (target == local) { selected = 0; break; }
            if ((it->ifa_flags & (IFF_BROADCAST | IFF_UP | IFF_LOOPBACK | IFF_POINTOPOINT)) != (IFF_UP | IFF_BROADCAST)) continue;
            uint32_t mask = ((struct sockaddr_in *)it->ifa_netmask)->sin_addr.s_addr;
            if (mask && (target & mask) == (local & mask) && (target & ~mask) && (target & ~mask) != ~mask)
                selected = target;
        }
    }
    freeifaddrs(list);
    return selected;
}

static nw_connection_t pending;
static uint64_t path_generation;
void oink_probe_local_peer(const uint32_t *addresses, size_t count) {
    uint32_t address = select_peer(addresses, count);
    dispatch_queue_t queue = permission_queue();
    dispatch_async(queue, ^{
        const uint64_t token = ++path_generation;
        if (pending) { nw_connection_cancel(pending); pending = nil; }
        if (!address) { oink_observe_local_path(0); return; }

        // TN3179: connecting a fresh UDP socket requests local access without
        // sending a packet. Our long-lived QUIC socket can fail silently at login.
        struct sockaddr_in peer = { .sin_len = sizeof(peer), .sin_family = AF_INET,
                                    .sin_port = htons(9), .sin_addr.s_addr = address };
        int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
        if (fd >= 0) {
            int rc = connect(fd, (struct sockaddr *)&peer, sizeof(peer));
            close(fd);
            if (!rc) { oink_observe_local_path(1); return; }
        }

        // An unreachable host alone is not permission denial. Ask the current
        // path for a policy reason and wait for a decision without sending data.
        oink_observe_local_path(3);
        nw_endpoint_t endpoint = nw_endpoint_create_address((struct sockaddr *)&peer);
        nw_parameters_t params = nw_parameters_create_secure_udp(NW_PARAMETERS_DISABLE_PROTOCOL, NW_PARAMETERS_DEFAULT_CONFIGURATION);
        pending = nw_connection_create(endpoint, params);
        if (!pending) return;
        nw_connection_set_queue(pending, queue);
        nw_connection_set_state_changed_handler(pending, ^(nw_connection_state_t state, nw_error_t error) {
            (void)error;
            if (token != path_generation || !pending) return;
            if (state == nw_connection_state_waiting || state == nw_connection_state_failed) {
                nw_path_t path = nw_connection_copy_current_path(pending);
                if (path && nw_path_get_unsatisfied_reason(path) == nw_path_unsatisfied_reason_local_network_denied)
                    oink_observe_local_path(2);
            }
            if (state == nw_connection_state_ready) oink_observe_local_path(1);
            if (state == nw_connection_state_ready || state == nw_connection_state_failed) {
                nw_connection_cancel(pending);
                pending = nil;
            }
        });
        nw_connection_start(pending);
    });
}

// A user-initiated Grant also works before the first device has been paired.
static nw_browser_t browser;
static uint64_t generation;
void oink_request_local_network(void) {
    dispatch_queue_t queue = permission_queue();
    dispatch_async(queue, ^{
        const uint64_t requested = ++generation;
        if (browser) nw_browser_cancel(browser);
        nw_browse_descriptor_t descriptor = nw_browse_descriptor_create_bonjour_service("_oink._udp", "local.");
        browser = nw_browser_create(descriptor, nw_parameters_create_secure_udp(NW_PARAMETERS_DISABLE_PROTOCOL, NW_PARAMETERS_DEFAULT_CONFIGURATION));
        nw_browser_set_queue(browser, queue);
        nw_browser_set_state_changed_handler(browser, ^(nw_browser_state_t state, nw_error_t error) {
            (void)state;
            if (requested != generation) return;
            if (error && nw_error_get_error_domain(error) == nw_error_domain_dns &&
                (nw_error_get_error_code(error) == -65570 || nw_error_get_error_code(error) == -65555))
                oink_observe_local_network(2); // PolicyDenied / NoAuth.
        });
        // Ready means the browser started, not that a protected query succeeded.
        nw_browser_set_browse_results_changed_handler(browser, ^(nw_browse_result_t old, nw_browse_result_t result, bool complete) {
            (void)old; (void)complete;
            if (requested == generation && result) oink_observe_local_network(1);
        });
        nw_browser_start(browser);
    });
}
