// Prints tests/vectors.txt: what the MeshCore C++ code (meshcore-fw, MIT) computes for fixed inputs. Built unmodified against
// its src/Utils.cpp, src/Packet.cpp and the Crypto library it uses (rweather, MIT), with Stream.h and Arduino.h from its
// test mocks on the include path, outside this repository (meshcore-fw is read-only reference):
//   g++ -std=c++17 -I $FW/src -I $CRYPTO -I $MOCKS_STREAM_ONLY gen_vectors.cpp $FW/src/Utils.cpp $FW/src/Packet.cpp \
//       $CRYPTO/{AES128,AESCommon,BlockCipher,SHA256,Hash,Crypto}.cpp -o gen && ./gen > vectors.txt
// Not built by any gate; regenerate only when the wire format changes.
#include <cstdio>
#include <cstring>
#include <vector>
#include "Utils.h"
#include "Packet.h"
using namespace mesh;
static void hex(const char* n, const uint8_t* d, size_t l){ printf("%s=", n); for(size_t i=0;i<l;i++) printf("%02x", d[i]); printf("\n"); }
int main(){
  uint8_t s16[32]={0}, s32[32];
  for(int i=0;i<16;i++) s16[i]=0x10+i;
  for(int i=0;i<32;i++) s32[i]=0xA0+i;
  uint8_t h[1];
  Utils::sha256(h,1,s16,16); hex("hash16",h,1);
  Utils::sha256(h,1,s32,32); hex("hash32",h,1);
  hex("secret16",s16,32); hex("secret32",s32,32);
  struct Case { const char* name; const uint8_t* s; int klen; uint16_t type; std::vector<uint8_t> blob; };
  std::vector<Case> cases = {
    {"a16", s16, 16, 0x0001, {}},
    {"b16", s16, 16, 0x1234, {1,2,3,4,5}},
    {"c32", s32, 32, 0xBEEF, std::vector<uint8_t>(13,0x77)},
    {"d32", s32, 32, 0x0102, std::vector<uint8_t>(MAX_GROUP_DATA_LENGTH,0x5A)},
  };
  for (auto& c : cases) {
    uint8_t temp[3+MAX_GROUP_DATA_LENGTH]; temp[0]=c.type&0xff; temp[1]=c.type>>8; temp[2]=c.blob.size();
    if(!c.blob.empty()) memcpy(temp+3,c.blob.data(),c.blob.size());
    uint8_t out[MAX_PACKET_PAYLOAD+2];
    int n = Utils::encryptThenMAC(c.s, out, temp, 3+c.blob.size());
    char nm[32];
    uint8_t full[200]; Utils::sha256(full,1,c.s,c.klen); memcpy(full+1,out,n);
    snprintf(nm,32,"%s_payload",c.name); hex(nm,full,n+1);
    Packet p; p.header = (PAYLOAD_TYPE_GRP_DATA<<PH_TYPE_SHIFT)|ROUTE_TYPE_FLOOD; p.path_len=2; p.path[0]=0xAA; p.path[1]=0xBB; p.payload_len=n+1; memcpy(p.payload,full,n+1);
    uint8_t raw[256]; int rl=p.writeTo(raw); snprintf(nm,32,"%s_raw",c.name); hex(nm,raw,rl);
  }
  Packet t; t.header=(PAYLOAD_TYPE_ACK<<PH_TYPE_SHIFT)|ROUTE_TYPE_TRANSPORT_FLOOD; t.transport_codes[0]=0x1234; t.transport_codes[1]=0xABCD; t.path_len=0x42; for(int i=0;i<4;i++){t.path[2*i]=i; t.path[2*i+1]=0x80+i;} t.payload_len=4; t.payload[0]=9;t.payload[1]=8;t.payload[2]=7;t.payload[3]=6;
  uint8_t raw[256]; int rl=t.writeTo(raw); hex("transport_raw",raw,rl);
  uint8_t hh[8]; t.calculatePacketHash(hh); hex("transport_hash",hh,8);
  Packet d; d.header=(PAYLOAD_TYPE_TXT_MSG<<PH_TYPE_SHIFT)|ROUTE_TYPE_DIRECT; d.path_len=3; d.path[0]=1;d.path[1]=2;d.path[2]=3; d.payload_len=2; d.payload[0]=0xDE; d.payload[1]=0xAD;
  rl=d.writeTo(raw); hex("direct_raw",raw,rl); d.calculatePacketHash(hh); hex("direct_hash",hh,8);
}
