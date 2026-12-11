# The `aux` container: publishes the loopback-only Web UI of the core to the
# pod network (the core refuses any bind other than loopback), and is the place
# where evorch-pod-setup and evorch-pod-cli are run.
pod_gate
exec socat TCP-LISTEN:8080,fork,reuseaddr TCP:127.0.0.1:7878
