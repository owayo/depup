"""OSV.dev の /v1/query と /v1/querybatch の往復時間を比べる。

使い方:
    python3 probe.py <depup --dry-run --json の出力> <並列数> [倍数...]

depup の出力にある更新先 (crates.io の名前と版) を照会に使う。
/v1/query を <並列数> 並列で 1 件ずつ送った時間と、同じ照会を
/v1/querybatch で 1 回に送った時間を、CSV で標準出力へ書く。
倍数を指定すると、照会を繰り返して件数を増やした /v1/querybatch の時間も測る。
結果はネットワークと OSV の状態に左右される。標準ライブラリだけを使う。
"""

import json
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor

QUERY = "https://api.osv.dev/v1/query"
BATCH = "https://api.osv.dev/v1/querybatch"


def post(url, body):
    """`body` を JSON で POST し、往復の秒数と応答の JSON を返す。"""
    request = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        headers={
            "Content-Type": "application/json",
            "User-Agent": "depup-benchmark",
        },
    )
    started = time.perf_counter()
    with urllib.request.urlopen(request, timeout=60) as response:
        payload = json.loads(response.read())
    return time.perf_counter() - started, payload


def main():
    """引数の depup の出力から照会を作り、両方の API の時間を CSV で書く。"""
    if len(sys.argv) < 3:
        sys.exit("usage: probe.py <depup --json output> <workers> [factors...]")
    with open(sys.argv[1], encoding="utf-8") as report_file:
        report = json.load(report_file)
    workers = int(sys.argv[2])
    factors = [int(factor) for factor in sys.argv[3:]]
    queries = [
        {
            "package": {"name": update["name"], "ecosystem": "crates.io"},
            "version": update["to"],
        }
        for manifest in report["manifests"]
        for update in manifest["updates"]
    ]
    print("request,queries,workers,seconds,with_vulns")

    started = time.perf_counter()
    with ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(lambda query: post(QUERY, query), queries))
    seconds = time.perf_counter() - started
    with_vulns = sum(1 for _, payload in results if payload.get("vulns"))
    print(f"query,{len(queries)},{workers},{seconds:.3f},{with_vulns}")

    for factor in [1, *factors]:
        batch = queries * factor
        seconds, payload = post(BATCH, {"queries": batch})
        with_vulns = sum(1 for result in payload["results"] if result.get("vulns"))
        print(f"querybatch,{len(batch)},1,{seconds:.3f},{with_vulns}")


if __name__ == "__main__":
    main()
