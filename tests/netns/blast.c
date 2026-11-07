// blast: send UDP datagrams of SIZE bytes to a port at RATE packets/s for SECS seconds (sendmmsg, paced). sink: count what arrives on a port.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
static double now(){ struct timespec t; clock_gettime(CLOCK_MONOTONIC,&t); return t.tv_sec+t.tv_nsec/1e9; }
static unsigned long long nsnow(){ struct timespec t; clock_gettime(CLOCK_MONOTONIC,&t); return (unsigned long long)t.tv_sec*1000000000ULL+t.tv_nsec; }
static int cmpd(const void*a,const void*b){ double x=*(double*)a,y=*(double*)b; return x<y?-1:x>y; }
int main(int argc,char**argv){
  if(argc<2) return 2;
  if(!strcmp(argv[1],"sink")){           // sink PORT SECS
    int port=atoi(argv[2]); double secs=atof(argv[3]);
    int s=socket(AF_INET,SOCK_DGRAM,0); int rb=64<<20; setsockopt(s,SOL_SOCKET,SO_RCVBUF,&rb,sizeof rb);
    struct sockaddr_in a={.sin_family=AF_INET,.sin_port=htons(port),.sin_addr.s_addr=htonl(INADDR_LOOPBACK)}; if(bind(s,(void*)&a,sizeof a)){perror("bind");return 1;}
    enum{N=64}; static char buf[N][2048]; struct iovec iov[N]; struct mmsghdr m[N]; for(int i=0;i<N;i++){iov[i].iov_base=buf[i];iov[i].iov_len=2048;m[i].msg_hdr=(struct msghdr){.msg_iov=&iov[i],.msg_iovlen=1};}
    struct timeval tv={1,0}; setsockopt(s,SOL_SOCKET,SO_RCVTIMEO,&tv,sizeof tv);
    long n=0, ooo=0; unsigned prev=0; int have=0; double t0=0,t1=0; double end=now()+secs+3; static double lat[4000000]; long nl=0; long slow=0;
    while(now()<end){ int r=recvmmsg(s,m,N,0,NULL); if(r<=0){ if(n>0 && now()-t1>1.5) break; continue;} if(!t0) t0=now(); t1=now();
      for(int i=0;i<r;i++){ unsigned q; memcpy(&q,buf[i],4); q=ntohl(q); if(have && q<prev) ooo++; prev=q; have=1; n++; unsigned long long ts; memcpy(&ts,buf[i]+4,8); double d=(double)(nsnow()-ts)/1e6; if(nl<4000000) lat[nl++]=d; if(d>100) slow++; } }
    qsort(lat,nl,sizeof(double),cmpd);
    printf("received %ld out_of_order %ld over %.2fs = %.0f pps | delay ms p50 %.1f p90 %.1f p99 %.1f max %.1f | >100ms: %ld\n",n,ooo,t1-t0,n/(t1-t0>0?t1-t0:1),nl?lat[nl/2]:0,nl?lat[nl*9/10]:0,nl?lat[nl*99/100]:0,nl?lat[nl-1]:0,slow); return 0; }
  // blast PORT RATE SECS SIZE
  int port=atoi(argv[2]); double rate=atof(argv[3]), secs=atof(argv[4]); int size=atoi(argv[5]);
  int s=socket(AF_INET,SOCK_DGRAM,0); int sb=16<<20; setsockopt(s,SOL_SOCKET,SO_SNDBUF,&sb,sizeof sb);
  struct sockaddr_in a={.sin_family=AF_INET,.sin_port=htons(port),.sin_addr.s_addr=htonl(INADDR_LOOPBACK)}; connect(s,(void*)&a,sizeof a);
  enum{N=32}; static char buf[N][2048]; struct iovec iov[N]; struct mmsghdr m[N]; for(int i=0;i<N;i++){memset(buf[i],'x',size);iov[i].iov_base=buf[i];iov[i].iov_len=size;m[i].msg_hdr=(struct msghdr){.msg_iov=&iov[i],.msg_iovlen=1};}
  unsigned seq=0; long sent=0; double t0=now(); double end=t0+secs;
  while(now()<end){ double due=t0+sent/rate; double d=due-now(); if(d>0.0005){ struct timespec ts={0,(long)(d*1e9)}; nanosleep(&ts,NULL); continue; }
    for(int i=0;i<N;i++){ unsigned q=htonl(seq++); memcpy(buf[i],&q,4); unsigned long long ts=nsnow(); memcpy(buf[i]+4,&ts,8);} int r=sendmmsg(s,m,N,0); if(r>0) sent+=r; }
  printf("sent %ld in %.2fs = %.0f pps\n",sent,now()-t0,sent/(now()-t0)); return 0; }
