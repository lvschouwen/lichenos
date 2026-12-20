// Prints the `admin_*` lines of tests/vectors.txt: what the MeshCore C++ code puts on air and in its answers for remote
// admin of a repeater. The ciphers and the MAC are the firmware's own `Utils::encryptThenMAC` (Utils.cpp, with the Crypto
// library); the Cayenne LPP bytes are written by the CayenneLPP library the firmware's `SensorManager` uses; the statistics
// struct is `RepeaterStats` of examples/simple_repeater/MyMesh.h, repeated here verbatim (the header pulls in the whole
// repeater). The packet layouts around them are the firmware's memcpys repeated (`Mesh::createDatagram`,
// `Mesh::createAnonDatagram`, `BaseChatMesh::sendLogin`/`sendRequest`, `MyMesh::handleLoginReq`/`handleRequest`): building
// a `Mesh` needs the whole dispatcher. Build, outside this repository (STUBS is the empty-header directory of gen_scope.cpp):
//   g++ -std=c++17 -include cstdint -I $STUBS -I $FW/src -I $CRYPTO -I $LPP/src gen_admin.cpp $FW/src/Utils.cpp $LPP/src/CayenneLPP.cpp $LPP/src/CayenneLPPPolyline.cpp \
//       $CRYPTO/{SHA256,Hash,Crypto,AES128,AESCommon,BlockCipher}.cpp -o gen_admin && ./gen_admin >> vectors.txt
// Not built by any gate; regenerate only when the wire format changes.
#include <cstdio>
#include <cstring>
#include "Utils.h"
#include "CayenneLPP.h"
static void hex(const char* n, const uint8_t* d, size_t l){ printf("%s=", n); for(size_t i=0;i<l;i++) printf("%02x", d[i]); printf("\n"); }

struct RepeaterStats {
  uint16_t batt_milli_volts;
  uint16_t curr_tx_queue_len;
  int16_t  noise_floor;
  int16_t  last_rssi;
  uint32_t n_packets_recv;
  uint32_t n_packets_sent;
  uint32_t total_air_time_secs;
  uint32_t total_up_time_secs;
  uint32_t n_sent_flood, n_sent_direct;
  uint32_t n_recv_flood, n_recv_direct;
  uint16_t err_events;
  int16_t  last_snr;   // x 4
  uint16_t n_direct_dups, n_flood_dups;
  uint32_t total_rx_air_time_secs;
  uint32_t n_recv_errors;
};

int main(){
  uint8_t secret[32], mine[32], theirs[32];
  for (int i = 0; i < 32; i++) { secret[i] = 0x40 + i; mine[i] = 0x80 + i; theirs[i] = 0xC0 + i; }
  uint8_t tmp[256], out[256], enc[256];
  hex("admin_secret", secret, 32); hex("admin_mine", mine, 32); hex("admin_theirs", theirs, 32);
  // login: ANON_REQ = dest hash || our public key || MAC+cipher(timestamp || password)
  { uint32_t now = 0x65432100; memcpy(tmp, &now, 4); const char* pw = "hunter2"; memcpy(&tmp[4], pw, strlen(pw));
    int n = 0; out[n++] = theirs[0]; memcpy(&out[n], mine, 32); n += 32;
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 4 + strlen(pw)); hex("admin_login_anon", out, n); }
  // a login with a blank password (the ACL check): the plaintext is the timestamp and nothing else
  { uint32_t now = 0x65432101; memcpy(tmp, &now, 4);
    int n = 0; out[n++] = theirs[0]; memcpy(&out[n], mine, 32); n += 32;
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 4); hex("admin_login_blank_anon", out, n); }
  // a request: REQ = dest hash || src hash || MAC+cipher(tag || type || 4 reserved || 4 random)
  auto req = [&](const char* name, uint8_t type) {
    uint32_t tag = 0x11223344; memcpy(tmp, &tag, 4); tmp[4] = type; memset(&tmp[5], 0, 4);
    const uint8_t rnd[4] = {0xDE, 0xAD, 0xBE, 0xEF}; memcpy(&tmp[9], rnd, 4);
    int n = 0; out[n++] = theirs[0]; out[n++] = mine[0];
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 13); hex(name, out, n); };
  req("admin_req_status", 0x01); req("admin_req_telemetry", 0x03);
  // neighbours request, as the apps build it: tag || 6 || version 0 || count || offset (u16) || order || prefix length || random
  { uint32_t tag = 0x55667788; memcpy(tmp, &tag, 4); tmp[4] = 0x06; tmp[5] = 0; tmp[6] = 8; uint16_t off = 2; memcpy(&tmp[7], &off, 2);
    tmp[9] = 2; tmp[10] = 4; const uint8_t rnd[4] = {1, 2, 3, 4}; memcpy(&tmp[11], rnd, 4);
    int n = 0; out[n++] = theirs[0]; out[n++] = mine[0];
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 15); hex("admin_req_neighbours", out, n); }
  // login OK response: RESPONSE = dest hash || src hash || MAC+cipher(timestamp || 0 || 0 || is_admin || perms || random || version)
  { uint32_t now = 0x65432200; memcpy(tmp, &now, 4); tmp[4] = 0; tmp[5] = 0; tmp[6] = 1; tmp[7] = 0x03;
    const uint8_t rnd[4] = {9, 8, 7, 6}; memcpy(&tmp[8], rnd, 4); tmp[12] = 2;
    int n = 0; out[n++] = mine[0]; out[n++] = theirs[0];
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 13); hex("admin_resp_login", out, n);
    hex("admin_resp_login_plain", tmp, 13); }
  // the statistics reply: tag, then the struct as memcpy'd
  { RepeaterStats s; memset(&s, 0, sizeof s);
    s.batt_milli_volts = 4012; s.curr_tx_queue_len = 3; s.noise_floor = -118; s.last_rssi = -97; s.n_packets_recv = 1234;
    s.n_packets_sent = 567; s.total_air_time_secs = 890; s.total_up_time_secs = 86400 * 3 + 5; s.n_sent_flood = 11;
    s.n_sent_direct = 22; s.n_recv_flood = 33; s.n_recv_direct = 44; s.err_events = 5; s.last_snr = -14; s.n_direct_dups = 6;
    s.n_flood_dups = 7; s.total_rx_air_time_secs = 8000; s.n_recv_errors = 99;
    uint32_t tag = 0x11223344; memcpy(tmp, &tag, 4); memcpy(&tmp[4], &s, sizeof s);
    printf("admin_stats_size=%02x\n", (unsigned)sizeof s); hex("admin_resp_status_plain", tmp, 4 + sizeof s);
    int n = 0; out[n++] = mine[0]; out[n++] = theirs[0];
    n += mesh::Utils::encryptThenMAC(secret, &out[n], tmp, 4 + sizeof s); hex("admin_resp_status", out, n); }
  // neighbours: tag || total (u16) || count (u16) || (key prefix || seconds ago (u32) || snr (i8)) each
  { uint32_t tag = 0x55667788; memcpy(tmp, &tag, 4); uint16_t total = 5, count = 2; memcpy(&tmp[4], &total, 2); memcpy(&tmp[6], &count, 2);
    int o = 8; for (int i = 0; i < 2; i++) { for (int k = 0; k < 4; k++) tmp[o++] = 0x10 * (i + 1) + k;
      uint32_t ago = 30 + 600 * i; memcpy(&tmp[o], &ago, 4); o += 4; int8_t snr = (int8_t)(i ? -22 : 26); memcpy(&tmp[o], &snr, 1); o++; }
    hex("admin_resp_neighbours_plain", tmp, o); }
  // telemetry: tag || Cayenne LPP of what a repeater with a battery, a temperature, a humidity, a pressure and a GPS sends
  { CayenneLPP lpp(64); lpp.addVoltage(1, 4.01f); lpp.addTemperature(1, 21.5f); lpp.addRelativeHumidity(2, 45.5f);
    lpp.addBarometricPressure(2, 1013.2f); lpp.addGPS(3, 52.6321f, 4.8212f, 3.5f); lpp.addLuminosity(4, 1234);
    uint32_t tag = 0x11223344; memcpy(tmp, &tag, 4); memcpy(&tmp[4], lpp.getBuffer(), lpp.getSize());
    hex("admin_resp_telemetry_plain", tmp, 4 + lpp.getSize()); }
  return 0; }
