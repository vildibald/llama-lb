# Lets gVisor run in the container of the sandboxes. Load it with
#   sudo cp apparmor.profile /etc/apparmor.d/llama-lb-sandbox
#   sudo apparmor_parser -r /etc/apparmor.d/llama-lb-sandbox
#
# It is the default profile of Docker with user namespaces and mounts, but without a network.
abi <abi/4.0>,
include <tunables/global>

profile llama-lb-sandbox flags=(attach_disconnected,mediate_deleted) {
  include <abstractions/base>

  userns,
  mount,
  umount,
  pivot_root,
  capability,
  file,
  network unix,
  network netlink,
  unix,

  ptrace (trace,read,tracedby,readby) peer=llama-lb-sandbox,
  signal (send,receive) peer=llama-lb-sandbox,
  signal (receive) peer=unconfined,
  signal (receive) peer=runc,
  signal (receive) peer=crun,

  deny @{PROC}/sysrq-trigger rwklx,
  deny @{PROC}/kcore rwklx,
  deny @{PROC}/sys/** wklx,
  deny /sys/** wklx,
  deny /sys/firmware/** rwklx,
  deny /sys/kernel/security/** rwklx,
  deny /sys/devices/virtual/powercap/** rwklx,
}
