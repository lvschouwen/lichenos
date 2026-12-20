// Prints the `trace_*` lines of tests/vectors.txt: a TRACE packet as `Mesh::createTrace` lays it out (tag, auth code, flags,
// then the route's hashes appended to the payload), sent direct with an empty path, and the same packet as it comes back
// from two repeaters (`Mesh::onRecvPacket` appends each hop's SNR in quarter dB to the path). The layout is the firmware's
// memcpys repeated here (building a `Mesh` needs the whole dispatcher); the bytes are written by the firmware's own
// `Packet::writeTo`. Build as gen_scope.cpp is built (only Packet.cpp, Utils.cpp and the Crypto library are needed):
//   g++ -std=c++17 -I $STUBS -I $FW/src -I $CRYPTO gen_trace.cpp $FW/src/Packet.cpp $FW/src/Utils.cpp \
//       $CRYPTO/{SHA256,Hash,Crypto,AES128,AESCommon,BlockCipher}.cpp -o gen_trace && ./gen_trace >> vectors.txt
#include <cstdio>
#include <cstring>
#include "Packet.h"
static void hex(const char* n, const uint8_t* d, size_t l){ printf("%s=", n); for(size_t i=0;i<l;i++) printf("%02x", d[i]); printf("\n"); }
int main(){
  mesh::Packet p; p.header = (PAYLOAD_TYPE_TRACE << PH_TYPE_SHIFT) | ROUTE_TYPE_DIRECT;
  uint32_t tag = 0x11223344, auth = 0x55667788; uint8_t flags = 0;
  memcpy(p.payload, &tag, 4); memcpy(&p.payload[4], &auth, 4); p.payload[8] = flags; p.payload_len = 9;
  const uint8_t route[] = {0xA1, 0xB2, 0xC3};
  memcpy(&p.payload[p.payload_len], route, 3); p.payload_len += 3;
  p.path_len = 0;
  uint8_t raw[256]; int rl = p.writeTo(raw); hex("trace_out_raw", raw, rl);
  // back at the sender after two hops: SNRs +6.25 dB (25) and -3.5 dB (-14), the way `(int8_t)(snr*4)` stores them
  p.path_len = 2; p.path[0] = 25; p.path[1] = (uint8_t)(int8_t)-14;
  rl = p.writeTo(raw); hex("trace_back_raw", raw, rl);
  return 0; }
