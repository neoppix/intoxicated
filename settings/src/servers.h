#pragma once

namespace intox {

/// `intoxicated-settings --servers`: the server list, driven by the client
/// over stdin and stdout. See servers.cpp.
int runServers(int argc, char **argv);

} // namespace intox
