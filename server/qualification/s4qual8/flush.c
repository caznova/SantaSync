/* Test process only. Stop at pack sync boundaries until the image model has
 * consumed the event. DROP deliberately violates the storage contract. */
#define _GNU_SOURCE
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <limits.h>

static int fence(int fd, long call) {
    char proc[64], path[PATH_MAX], ack;
    snprintf(proc,sizeof proc,"/proc/self/fd/%d",fd);
    ssize_t n=readlink(proc,path,sizeof path-1);
    if (n<0) return syscall(call,fd);
    path[n]=0;
    const char *root="/tmp/qual/live/packs";
    if (strncmp(path,root,strlen(root)) || (path[strlen(root)] && path[strlen(root)]!='/') || access("/tmp/qual/armed",F_OK))
        return syscall(call,fd);
    int drop=getenv("DROP") && strstr(path,".pack")!=NULL;
    int result=drop ? 0 : syscall(call,fd);
    if (result) return result;
    int sock=atoi(getenv("FENCE_FD"));
    if (dprintf(sock,"%c %s\n",drop?'D':'S',path)<0 || read(sock,&ack,1)!=1) _exit(120);
    return 0;
}
int fsync(int fd) {return fence(fd,SYS_fsync);}
int fdatasync(int fd) {return fence(fd,SYS_fdatasync);}
