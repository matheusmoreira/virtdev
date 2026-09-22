// Compile this against the same receiver and lease installer used by the VM.
#define main vm_init_main
#define ioctl fixture_ioctl
#include "vm_init.c"
#undef main
#undef ioctl
#include <assert.h>
#include <stdarg.h>

static const unsigned char mac[6] = {2, 0, 0, 0, 0, 2};
static const struct lease expected = {
    .address = {10, 42, 1, 22}, .mask = {255, 255, 255, 128},
    .router = {10, 42, 1, 1}, .server = {10, 42, 1, 1},
    .mtu = 1400, .lifetime = 3600, .renew = 1800, .rebind = 3150,
};
static unsigned configured;
int fixture_ioctl(int fd, unsigned long request, ...) {
    assert(fd == 123);
    va_list args; va_start(args, request); void *data = va_arg(args, void *); va_end(args);
    if (request == SIOCADDRT) {
        struct rtentry *route = data;
        struct sockaddr_in *gateway = (void *)&route->rt_gateway;
        assert(route->rt_flags == (RTF_UP | RTF_GATEWAY));
        assert(!strcmp(route->rt_dev, "eth0"));
        assert(!memcmp(&gateway->sin_addr, expected.router, 4));
        configured |= 8;
    } else {
        struct ifreq *iface = data;
        assert(!strcmp(iface->ifr_name, "eth0"));
        if (request == SIOCSIFMTU) { assert(iface->ifr_mtu == (int)expected.mtu); configured |= 4; }
        else {
            struct sockaddr_in *ip = (void *)&iface->ifr_addr;
            assert(ip->sin_family == AF_INET);
            assert(request == SIOCSIFADDR || request == SIOCSIFNETMASK);
            assert(!memcmp(&ip->sin_addr, request == SIOCSIFADDR ? expected.address : expected.mask, 4));
            configured |= request == SIOCSIFADDR ? 1 : 2;
        }
    }
    return 0;
}
static void sums(unsigned char frame[358]) {
    frame[24] = frame[25] = 0;
    unsigned sum = checksum(frame + 14, 20); frame[24] = sum >> 8; frame[25] = sum;
    frame[40] = frame[41] = 0;
    unsigned char pseudo[336] = {0};
    memcpy(pseudo, frame + 26, 8); pseudo[9] = 17;
    memcpy(pseudo + 10, frame + 38, 2); memcpy(pseudo + 12, frame + 34, 324);
    sum = checksum(pseudo, sizeof(pseudo)); if (!sum) sum = 65535;
    frame[40] = sum >> 8; frame[41] = sum;
}
static void reply(unsigned char frame[358], unsigned kind) {
    memset(frame, 0, 358); memset(frame, 255, 6);
    memcpy(frame + 6, "\x02\0\0\0\0\x01", 6);
    frame[12] = 8; frame[14] = 0x45; frame[16] = 1; frame[17] = 88; frame[22] = 64; frame[23] = 17;
    memcpy(frame + 26, expected.server, 4); memset(frame + 30, 255, 4);
    frame[35] = 67; frame[37] = 68; frame[38] = 1; frame[39] = 68;
    unsigned char *boot = frame + 42;
    boot[0] = 2; boot[1] = 1; boot[2] = 6; boot[10] = 0x80;
    memcpy(boot + 4, "VDNS", 4); memcpy(boot + 16, expected.address, 4);
    memcpy(boot + 28, mac, 6); memcpy(boot + 236, "\x63\x82\x53\x63", 4);
    const unsigned char options[] = {53,1,kind,54,4,10,42,1,1,
        61,7,1,2,0,0,0,0,2,1,4,255,255,255,128,3,4,10,42,1,1,
        26,2,5,120,51,4,0,0,14,16,58,4,0,0,7,8,59,4,0,0,12,78,255};
    memcpy(boot + 240, options, sizeof(options)); sums(frame);
}
static size_t option(const unsigned char *frame, unsigned kind) {
    for (size_t off = 282; frame[off] != 255; off += frame[off + 1] + 2)
        if (frame[off] == kind) return off;
    assert(0); return 0;
}
static unsigned rejected;
static void reject(unsigned char *frame) {
    struct lease lease;
    // Recompute checksums so identity/lease mutations exercise those checks.
    sums(frame);
    if (dhcp_reply(frame, 358, mac, 2, NULL, &lease)) { fprintf(stderr, "accepted invalid case %u\n", rejected); abort(); } ++rejected;
}
int main(void) {
    unsigned char valid[358], changed[358]; struct lease lease, offer;
    reply(valid, 2);
    assert(dhcp_reply(valid, sizeof(valid), mac, 2, NULL, &offer));
    assert(!memcmp(offer.address, expected.address, 4));
    assert(offer.lifetime == expected.lifetime && offer.renew == expected.renew && offer.rebind == expected.rebind);
    reply(changed, 5); assert(dhcp_reply(changed, sizeof(changed), mac, 5, &offer, &lease));
    configure_lease(123, &lease); assert(configured == 15);
    for (size_t n = 0; n < sizeof(valid); ++n)
        assert(!dhcp_reply(valid, n, mac, 2, NULL, &lease));
    // Ethernet/IP/UDP identity and complete BOOTP response identity.
    const size_t offsets[] = {0,6,12,14,23,26,30,34,35,36,37,42,43,44,45,46,52,54,66,70,278};
    for (size_t i = 0; i < sizeof(offsets)/sizeof(offsets[0]); ++i) {
        memcpy(changed, valid, sizeof(valid)); changed[offsets[i]] ^= 1; reject(changed);
    }
    memcpy(changed, valid, sizeof(valid)); changed[42] = 1; reject(changed); // original surviving mutant
    memcpy(changed, valid, sizeof(valid)); changed[20] = 0x20; reject(changed); // fragmented
    memcpy(changed, valid, sizeof(valid)); changed[17]--; reject(changed);
    memcpy(changed, valid, sizeof(valid)); changed[39]--; reject(changed);
    memcpy(changed, valid, sizeof(valid)); changed[24] ^= 1;
    assert(!dhcp_reply(changed, sizeof(changed), mac, 2, NULL, &lease));
    memcpy(changed, valid, sizeof(valid)); changed[40] ^= 1;
    assert(!dhcp_reply(changed, sizeof(changed), mac, 2, NULL, &lease));
    // Every required option must appear exactly once and have its defined size.
    const unsigned kinds[] = {53,54,61,1,3,26,51,58,59};
    for (size_t i = 0; i < sizeof(kinds)/sizeof(kinds[0]); ++i) {
        size_t off = option(valid, kinds[i]);
        memcpy(changed, valid, sizeof(valid)); changed[off] = 200; reject(changed);
        memcpy(changed, valid, sizeof(valid)); changed[off + 1] = 255; reject(changed);
        memcpy(changed, valid, sizeof(valid)); changed[334] = kinds[i];
        changed[335] = valid[off + 1]; memcpy(changed + 336, valid + off + 2, valid[off + 1]);
        changed[336 + valid[off + 1]] = 255; reject(changed);
    }
    const unsigned value_kinds[] = {53,54,61,1,3,26,51,58,59};
    for (size_t i = 0; i < sizeof(value_kinds)/sizeof(value_kinds[0]); ++i) {
        memcpy(changed, valid, sizeof(valid)); size_t off = option(valid, value_kinds[i]);
        memset(changed + off + 2, 0, changed[off + 1]); reject(changed);
    }
    memcpy(changed, valid, sizeof(valid)); memset(changed + 334, 0, sizeof(changed) - 334); reject(changed); // missing END
    reply(changed, 5); changed[61] ^= 1; sums(changed);
    assert(!dhcp_reply(changed, sizeof(changed), mac, 5, &offer, &lease));
    struct lease wrong_server = offer; wrong_server.server[3]++;
    reply(changed, 5); assert(!dhcp_reply(changed, sizeof(changed), mac, 5, &wrong_server, &lease));
    printf("PASS: DHCP offer/ACK, applied lease values, all truncations and %u invalid replies\n", rejected);
    return 0;
}
