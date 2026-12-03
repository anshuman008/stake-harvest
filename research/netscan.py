# Network-wide scan: undelegated lamports in native stake accounts, per validator.
import json, os, sys, base64, struct, time, urllib.request, threading
from concurrent.futures import ThreadPoolExecutor
RPC = os.environ["RPC_URL"]
STAKE = "Stake11111111111111111111111111111111111111"
U64MAX = 2**64 - 1
DATA = os.environ.get("DATA", "data"); os.makedirs(DATA, exist_ok=True)
OUT = f"{DATA}/net.jsonl"; ROWS = f"{DATA}/rows.tsv"
lock = threading.Lock()
def rpc(m, p, tries=6):
    for i in range(tries):
        try:
            r = urllib.request.Request(RPC, json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":p}).encode(), {"Content-Type":"application/json"})
            j = json.load(urllib.request.urlopen(r, timeout=600))
            if "error" in j: raise RuntimeError(j["error"])
            return j["result"]
        except Exception as e:
            if i == tries - 1: raise
            time.sleep(2 * (i + 1))
b58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
def b58e(b):
    n = int.from_bytes(b, "big"); s = ""
    while n: n, r = divmod(n, 58); s = b58[r] + s
    return "1" * (len(b) - len(b.lstrip(b"\0"))) + s
def scan(vote):
    accs = rpc("getProgramAccounts", [STAKE, {"encoding":"base64","dataSlice":{"offset":0,"length":180},
            "filters":[{"dataSize":200},{"memcmp":{"offset":124,"bytes":vote}}]}])
    n = live = 0; tot_idle = tot_st = 0; rows = []
    for a in accs:
        d = base64.b64decode(a["account"]["data"][0])
        if struct.unpack_from("<I", d, 0)[0] != 2: continue
        n += 1
        rent = struct.unpack_from("<Q", d, 4)[0]
        staker = b58e(d[12:44]); withdrawer = b58e(d[44:76])
        lk_ts, lk_ep = struct.unpack_from("<qQ", d, 76)
        stake, act, deact = struct.unpack_from("<QQQ", d, 156)
        if deact != U64MAX: continue          # deactivating/inactive: not "idle next to live stake"
        live += 1
        idle = a["account"]["lamports"] - stake - rent
        tot_st += stake
        if idle > 0:
            tot_idle += idle
            if idle >= 1_000_000:
                rows.append(f"{vote}\t{a['pubkey']}\t{withdrawer}\t{staker}\t{idle}\t{stake}\t{act}\t{lk_ts}\t{lk_ep}")
    with lock:
        with open(ROWS, "a") as f:
            if rows: f.write("\n".join(rows) + "\n")
        with open(OUT, "a") as f:
            f.write(json.dumps({"vote":vote,"accounts":n,"live":live,"delegated":tot_st,"idle":tot_idle,"rows":len(rows)}) + "\n")
    return vote, n, tot_idle
va = rpc("getVoteAccounts", [])
votes = [v["votePubkey"] for v in va["current"] + va["delinquent"]]
done = set()
if os.path.exists(OUT):
    done = {json.loads(l)["vote"] for l in open(OUT)}
todo = [v for v in votes if v not in done]
print(f"epoch {rpc('getEpochInfo', [])['epoch']}  votes {len(votes)}  todo {len(todo)}", flush=True)
k = 0
with ThreadPoolExecutor(int(os.environ.get("THREADS", "4"))) as ex:
    for vote, n, idle in ex.map(lambda v: (lambda r: r)(scan(v)), todo):
        k += 1
        if k % 50 == 0 or idle > 1000e9: print(f"{k}/{len(todo)}  {vote[:8]}  accts {n}  idle {idle/1e9:,.1f}", flush=True)
print("DONE", flush=True)
