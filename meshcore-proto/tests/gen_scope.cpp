// Prints the `scope_*` lines of tests/vectors.txt: the region (flood scope) key and the transport code the MeshCore C++ code
// computes (meshcore-fw `TransportKeyStore::getAutoKeyFor`, `TransportKey::calcTransportCode`, `Packet::writeTo`), built
// unmodified against the firmware's Crypto library (rweather, MIT). Only Arduino.h and Stream.h are stand-ins (the mocks of
// the firmware's own tests) and `helpers/IdentityStore.h` is an empty header, outside this repository:
//   g++ -std=c++17 -I $STUBS -I $FW/src -I $CRYPTO gen_scope.cpp $FW/src/helpers/TransportKeyStore.cpp $FW/src/Packet.cpp \
//       $FW/src/Utils.cpp $CRYPTO/{SHA256,Hash,Crypto,AES128,AESCommon,BlockCipher}.cpp -o gen_scope && ./gen_scope >> vectors.txt
// Not built by any gate; regenerate only when the wire format changes.
#include <cstdio>
#include <cstring>
#include "helpers/TransportKeyStore.h"
static void hex(const char* n, const uint8_t* d, size_t l){ printf("%s=", n); for(size_t i=0;i<l;i++) printf("%02x", d[i]); printf("\n"); }
int main(){
  const char* regions[] = {"#nl-hhw-badgetest", "#badgetest"};
  const char* tags[] = {"a", "b"};
  for (int r = 0; r < 2; r++) {
    TransportKeyStore s; TransportKey k;
    s.getAutoKeyFor(0, regions[r], k);
    char nm[48];
    snprintf(nm, sizeof nm, "scope_%s_key", tags[r]); hex(nm, k.key, 16);
    // a group text, a direct message and an advert-sized payload: the code covers the payload type and the payload
    struct { const char* tag; uint8_t type; int len; bool zero_hop; } cases[] = {
      {"grp", PAYLOAD_TYPE_GRP_TXT, 21, false}, {"txt", PAYLOAD_TYPE_TXT_MSG, 40, false}, {"adv", PAYLOAD_TYPE_ADVERT, 105, true},
    };
    for (auto& c : cases) {
      mesh::Packet p; p.header = (c.type << PH_TYPE_SHIFT); p.payload_len = c.len;
      for (int i = 0; i < c.len; i++) p.payload[i] = (uint8_t)(i * 7 + 3 + r);
      uint16_t code = k.calcTransportCode(&p);
      p.header |= c.zero_hop ? ROUTE_TYPE_TRANSPORT_DIRECT : ROUTE_TYPE_TRANSPORT_FLOOD;
      p.transport_codes[0] = code; p.transport_codes[1] = 0; p.path_len = 0;
      uint8_t raw[256]; int rl = p.writeTo(raw);
      uint8_t codeb[2] = {(uint8_t)(code & 0xff), (uint8_t)(code >> 8)};
      snprintf(nm, sizeof nm, "scope_%s_%s_code", tags[r], c.tag); hex(nm, codeb, 2);
      snprintf(nm, sizeof nm, "scope_%s_%s_raw", tags[r], c.tag); hex(nm, raw, rl);
    }
  }
  return 0;
}
