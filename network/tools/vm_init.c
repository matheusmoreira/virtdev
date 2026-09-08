#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <net/route.h>
#include <linux/if_packet.h>
#include <linux/if_ether.h>
#include <sys/wait.h>
#include <time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

static void stop(int status) {
    printf("VIRTDEV_SMOKE_%s\n", status ? "FAILED" : "PASSED");
    sync();
    reboot(RB_POWER_OFF);
    for (;;) pause();
}
static void check(int result, const char *operation) {
    if (result < 0) { perror(operation); stop(1); }
}
static void address(int fd, unsigned long request, const char *ip) {
    struct ifreq interface = {0};
    strcpy(interface.ifr_name, "eth0");
    struct sockaddr_in *address = (struct sockaddr_in *)&interface.ifr_addr;
    address->sin_family = AF_INET;
    inet_pton(AF_INET, ip, &address->sin_addr);
    check(ioctl(fd, request, &interface), "interface address");
}

static unsigned short checksum(const unsigned char *b, size_t n) {
    unsigned sum = 0;
    for (size_t i = 0; i < n; i += 2) sum += ((unsigned)b[i] << 8) | (i + 1 < n ? b[i + 1] : 0);
    while (sum >> 16) sum = (sum & 65535) + (sum >> 16);
    return (unsigned short)~sum;
}
static void dhcp(int config_fd) {
    struct ifreq iface = {0}; strcpy(iface.ifr_name, "eth0");
    check(ioctl(config_fd, SIOCGIFHWADDR, &iface), "DHCP MAC");
    unsigned char mac[6]; memcpy(mac, iface.ifr_hwaddr.sa_data, 6);
    check(ioctl(config_fd, SIOCGIFINDEX, &iface), "DHCP index");
    struct sockaddr_ll link = {.sll_family=AF_PACKET, .sll_protocol=htons(ETH_P_IP), .sll_ifindex=iface.ifr_ifindex, .sll_halen=6};
    memset(link.sll_addr, 255, 6);
    int fd = socket(AF_PACKET, SOCK_RAW, htons(ETH_P_IP)); check(fd, "DHCP raw socket");
    check(bind(fd, (struct sockaddr *)&link, sizeof(link)), "DHCP bind");
    struct timeval timeout = {.tv_sec=2};
    check(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)), "DHCP timeout");
    unsigned char address_bytes[4] = {0};
    for (int phase = 0; phase < 2; ++phase) {
        unsigned char frame[600] = {0}; memset(frame, 255, 6); memcpy(frame + 6, mac, 6);
        frame[12]=8; frame[14]=0x45; frame[22]=64; frame[23]=17;
        memset(frame+30, 255, 4); frame[35]=68; frame[37]=67;
        unsigned char *boot=frame+42; boot[0]=1; boot[1]=1; boot[2]=6;
        memcpy(boot+4, "VDNS", 4); boot[10]=0x80; memcpy(boot+28, mac, 6);
        memcpy(boot+236, "\x63\x82\x53\x63", 4);
        size_t n=240; boot[n++]=53; boot[n++]=1; boot[n++]=phase ? 3 : 1;
        boot[n++]=61; boot[n++]=7; boot[n++]=1; memcpy(boot+n,mac,6); n+=6;
        if (phase) {
            boot[n++]=50; boot[n++]=4; memcpy(boot+n,address_bytes,4); n+=4;
            boot[n++]=54; boot[n++]=4; memcpy(boot+n,"\x0a\0\0\x01",4); n+=4;
        }
        boot[n++]=255;
        unsigned total=20+8+n, udp=8+n;
        frame[16]=total>>8; frame[17]=total; frame[38]=udp>>8; frame[39]=udp;
        unsigned short sum=checksum(frame+14,20); frame[24]=sum>>8; frame[25]=sum;
        int received=0;
        for (int retry=0; retry<4 && !received; ++retry) {
            check(sendto(fd,frame,42+n,0,(struct sockaddr *)&link,sizeof(link)),"DHCP send");
            for (int reads=0; reads<64; ++reads) {
                unsigned char reply[1514]; ssize_t len=recv(fd,reply,sizeof(reply),0);
                if (len<0 && (errno==EAGAIN || errno==EWOULDBLOCK)) break;
                check(len,"DHCP receive");
                if (len<282 || reply[23]!=17 || reply[34]!=0 || reply[35]!=67 || memcmp(reply+46,"VDNS",4)) continue;
                const unsigned char *b=reply+42; int kind=0;
                for (size_t off=240; off+1<(size_t)len-42 && b[off]!=255;) {
                    if (b[off]==0) { ++off; continue; }
                    unsigned option=b[off++], size=b[off++];
                    if (off+size>(size_t)len-42) break;
                    if (option==53 && size==1) kind=b[off];
                    off+=size;
                }
                if (kind!=(phase ? 5 : 2)) continue;
                memcpy(address_bytes,b+16,4); received=1; break;
            }
        }
        if (!received) { puts("DHCP lease failed"); stop(1); }
    }
    if (memcmp(address_bytes,"\x0a\0\0\x02",4)) stop(1);
    close(fd); puts("DHCP offer and lease ACK verified");
}
static void probe_icmp(int family, const char *host, unsigned port, int ping, int expected_error) {
    int fd=socket(family,SOCK_DGRAM,ping ? (family==AF_INET ? IPPROTO_ICMP : IPPROTO_ICMPV6) : IPPROTO_UDP);
    check(fd,"probe socket");
    if(expected_error==EMSGSIZE) {
        int mode=IP_PMTUDISC_DO;
        check(setsockopt(fd,family==AF_INET ? IPPROTO_IP : IPPROTO_IPV6,
            family==AF_INET ? IP_MTU_DISCOVER : IPV6_MTU_DISCOVER,&mode,sizeof(mode)),"probe DF");
    }
    struct timeval timeout={.tv_sec=3};
    setsockopt(fd,SOL_SOCKET,SO_RCVTIMEO,&timeout,sizeof(timeout));
    struct sockaddr_storage storage={0}; socklen_t len;
    if(family==AF_INET) {
        struct sockaddr_in *address=(void *)&storage;
        address->sin_family=family; address->sin_port=htons(port);
        inet_pton(family,host,&address->sin_addr); len=sizeof(*address);
    } else {
        struct sockaddr_in6 *address=(void *)&storage;
        address->sin6_family=family; address->sin6_port=htons(port);
        inet_pton(family,host,&address->sin6_addr); len=sizeof(*address);
    }
    check(connect(fd,(void *)&storage,len),"probe connect");
    unsigned char data[1400]={0}; size_t size=expected_error==EMSGSIZE ? sizeof(data) : 64;
    if(ping) {
        data[0]=family==AF_INET ? 8 : 128; data[7]=37;
        memcpy(data+8,"virtdev-ping",12);
        if(family==AF_INET) { unsigned sum=checksum(data,size); data[2]=sum>>8; data[3]=sum; }
    }
    check(send(fd,data,size,0),"probe send");
    ssize_t received=recv(fd,data,sizeof(data),0);
    if(ping) {
        if(received!=(ssize_t)size || data[0]!=(family==AF_INET ? 0 : 129) || data[7]!=37 || memcmp(data+8,"virtdev-ping",12)) {
            perror("echo reply"); stop(1);
        }
    } else if(received>=0 || errno!=expected_error) {
        printf("expected ICMP error %d, got %zd errno=%d\n",expected_error,received,errno); stop(1);
    }
    if(expected_error==EMSGSIZE) {
        // The ICMP quote must also install a usable PMTU in the real guest.
        if(send(fd,data,size,0)>=0 || errno!=EMSGSIZE) { puts("guest PMTU was not updated"); stop(1); }
    }
    close(fd);
}

static void command(const char *program, char *const argv[]) {
    pid_t child=fork(); check(child,"fork");
    if (!child) { execv(program,argv); perror(program); _exit(127); }
    int status; check(waitpid(child,&status,0),"wait");
    if (!WIFEXITED(status) || WEXITSTATUS(status)) { printf("command failed: %s status=%d\n",program,status); stop(1); }
}
int main(void) {
    int console = open("/dev/console", O_RDWR);
    if (console >= 0) { dup2(console, 0); dup2(console, 1); dup2(console, 2); }
    setvbuf(stdout, NULL, _IONBF, 0);
    mount("proc", "/proc", "proc", 0, NULL);
    mount("sysfs", "/sys", "sysfs", 0, NULL);
    mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
    mount("tmpfs", "/run", "tmpfs", 0, NULL);
    const char *modules[] = {"/failover.ko", "/net_failover.ko", "/virtio_net.ko"};
    for (unsigned i = 0; i < sizeof(modules)/sizeof(modules[0]); ++i) {
        int fd = open(modules[i], O_RDONLY);
        check(fd, "open module");
        check(syscall(SYS_finit_module, fd, "", 0), modules[i]);
        close(fd);
    }
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    check(fd, "configuration socket");

    struct ifreq interface = {0};
    strcpy(interface.ifr_name, "eth0");
    interface.ifr_flags = IFF_UP | IFF_RUNNING;
    check(ioctl(fd, SIOCSIFFLAGS, &interface), "interface up");
    dhcp(fd);
    address(fd, SIOCSIFADDR, "10.0.0.2");
    address(fd, SIOCSIFNETMASK, "255.255.255.0");
    strcpy(interface.ifr_name, "lo");
    check(ioctl(fd, SIOCSIFFLAGS, &interface), "loopback up");
    pid_t sshd=fork(); check(sshd,"sshd fork");
    if (!sshd) { execl("/usr/bin/sshd","/usr/bin/sshd","-D","-e","-f","/etc/sshd_config",NULL); perror("sshd"); _exit(127); }
    struct rtentry route = {0};
    route.rt_dst.sa_family = route.rt_genmask.sa_family = AF_INET;
    struct sockaddr_in *gateway = (struct sockaddr_in *)&route.rt_gateway;
    gateway->sin_family = AF_INET;
    inet_pton(AF_INET, "10.0.0.1", &gateway->sin_addr);
    route.rt_flags = RTF_UP | RTF_GATEWAY;
    route.rt_dev = "eth0";
    check(ioctl(fd, SIOCADDRT, &route), "default route");
    close(fd);
    char target[64] = {0};
    unsigned port = 0;
    FILE *config = fopen("/target", "r");
    if (!config || fscanf(config, "%63s %u", target, &port) != 2) stop(1);
    fclose(config);
    struct sockaddr_in endpoint = {.sin_family = AF_INET, .sin_port = htons(port)};
    inet_pton(AF_INET, target, &endpoint.sin_addr);
    fd = socket(AF_INET, SOCK_STREAM, 0);
    check(fd, "TCP socket");
    alarm(15);
    check(connect(fd, (struct sockaddr *)&endpoint, sizeof(endpoint)), "TCP connect");
    printf("guest connected to controlled upstream %s:%u\n", target, port);
    unsigned char bytes[4096];
    size_t sent = 0;
    while (sent < 65536) {
        size_t length = sizeof(bytes);
        if (length > 65536 - sent) length = 65536 - sent;
        for (size_t i = 0; i < length; ++i) bytes[i] = (sent + i) % 251;
        ssize_t n = write(fd, bytes, length);
        check(n, "TCP send");
        if (!n) stop(1);
        sent += n;
    }
    check(shutdown(fd, SHUT_WR), "guest FIN");
    size_t received = 0;
    for (;;) {
        ssize_t n = read(fd, bytes, sizeof(bytes));
        check(n, "TCP read");
        if (!n) break;
        for (ssize_t i = 0; i < n; ++i) {
            if (bytes[i] != (unsigned char)(((received + i) % 251) ^ 0x5a)) {
                puts("reply mismatch"); stop(1);
            }
        }
        received += n;
    }
    close(fd);
    alarm(0);
    printf("guest TCP bytes: sent=%zu received=%zu, both FINs observed\n", sent, received);

    if (received != 65536) stop(1);
    fd=socket(AF_INET,SOCK_DGRAM,0); check(fd,"UDP socket");
    check(connect(fd,(struct sockaddr *)&endpoint,sizeof(endpoint)),"UDP connect");
    struct timeval timeout={.tv_sec=5}; setsockopt(fd,SOL_SOCKET,SO_RCVTIMEO,&timeout,sizeof(timeout));
    unsigned char datagram[8192]; for(size_t i=0;i<sizeof(datagram);++i) datagram[i]=i%251;
    check(send(fd,datagram,sizeof(datagram),0),"UDP fragmented send");
    ssize_t n=recv(fd,datagram,sizeof(datagram),0); check(n,"UDP fragmented receive");
    if(n!=(ssize_t)sizeof(datagram)) stop(1);
    for(size_t i=0;i<sizeof(datagram);++i) if(datagram[i]!=(unsigned char)((i%251)^0x5a)) stop(1);
    close(fd); puts("UDP fragments verified through guest kernel");
    int configured=0;
    for(int wait=0;wait<12 && !configured;++wait) {
        FILE *addrs=fopen("/proc/net/if_inet6","r");
        char line[256];
        if(addrs) {
            while(fgets(line,sizeof(line),addrs)) {
                unsigned idx,prefix,scope,flags; char addr[33],name[32];
                if(sscanf(line,"%32s %x %x %x %x %31s",addr,&idx,&prefix,&scope,&flags,name)==6 && !strncmp(addr,"fd007664",8) && !(flags&0x40)) configured=1;
            }
            fclose(addrs);
        }
        if(!configured) sleep(1);
    }
    if(!configured) { puts("SLAAC did not configure an address"); stop(1); }
    FILE *ping_range=fopen("/proc/sys/net/ipv4/ping_group_range","w");
    if(!ping_range) { perror("guest ping group range"); stop(1); }
    fputs("0 65535\n",ping_range); fclose(ping_range);
    puts("SLAAC address configured by kernel");
    probe_icmp(AF_INET,"192.0.2.1",0,1,0);
    probe_icmp(AF_INET6,"2001:db8::1",0,1,0);
    probe_icmp(AF_INET,"192.0.2.1",port+1,0,ECONNREFUSED);
    probe_icmp(AF_INET6,"2001:db8::1",port+1,0,ECONNREFUSED);
    probe_icmp(AF_INET,"198.18.0.1",port,0,EMSGSIZE);
    probe_icmp(AF_INET6,"2001:db8::2",port,0,EMSGSIZE);
    puts("Dual-stack echo, refusal errors and guest PMTU updates verified");
    char url[128]; snprintf(url,sizeof(url),"http://packages.test:%u/smoke.pkg.tar.zst",port);
    char *curl_argv[]={"curl","--fail","--max-time","15","--ipv6","--output","/smoke.pkg.tar.zst",url,NULL};
    command("/usr/bin/curl",curl_argv);
    char *pacman_argv[]={"pacman","--config","/etc/pacman.conf","--noconfirm","--nodeps","-U","/smoke.pkg.tar.zst",NULL};
    command("/usr/bin/pacman",pacman_argv);
    if(access("/usr/share/virtdev-network-smoke/result",R_OK)) stop(1);
    puts("IPv6-only DNS, IPv6 package download, package installation verified");
    for(int wait=0;wait<15 && access("/ssh-ok",F_OK);++wait) sleep(1);
    if(access("/ssh-ok",F_OK)) { puts("SSH verification missing"); stop(1); }
    puts("Real SSH command verified");
    stop(0);
}
