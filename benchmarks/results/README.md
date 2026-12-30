# turul-rt and turul-http against the released server

The 0.3.0 server (revision f4c31c5) on each backend, measured with the released axum server in one session on 2026-12-30, same load binary, default settings. No run was refused. Rows: `turul.tsv` and `turul-nodelay-stream.tsv`; the tables come from `summary.py`.

**Processor time per operation**, medians against axum at the same rate (every rate of a shape):

| Shape | Tokio backend | Native backend |
| --- | ---: | ---: |
| `card` | +3 to +4% | +30 to +33% |
| `get` | +1 to +5% | +26 to +36% |
| `list` | +2 to +6% | +25 to +37% |
| `send` | -2 to 0% | +18 to +22% |
| `send-jsonrpc` | +2 to +4% | +22 to +26% |
| `stream` | -6 to -2% | +12 to +18% |
| `subscribe` | +12% | +28% |
| `cancel` | +4 to +8% | +19 to +31% |

`stream` is compared with the `nodelay` server's rows as well as the released one's.

**Latency:**

- Median request latency of reads and sends is within 1 µs of axum on Tokio and 0 to 4 µs above it on native. `subscribe` delivery is 2 µs above on Tokio and 16 µs above on native (176 against 160 µs).
- `stream` median: unchanged on Tokio, about 20% lower on native (101 to 108 µs against 124 to 133 µs). Both set `TCP_NODELAY`, so neither has the released server's 40 ms p99.
- `send` p99 is 23 to 34% lower on both backends (24 ms on Tokio and 25 ms on native against 37 ms, at the lower rate), and peak memory 25% lower: each stored task costs less.
- Reads on native at the lower rate have a p99 of about 28 µs against 400 to 600 µs on either Tokio server. At the higher rate native is still lower, but one `get` run reached 8.8 ms.
- `cancel` median is about 30 µs on native against 101 ms on both Tokio servers, with the same 100 ms p99. The handler reads the task once and then every 100 ms; on native the executor has usually committed before that first read. This is the order of two tasks, not less work.
- The status probe waits longer under fast streams: at 3500 a second its p99 is about 100 µs on both new backends against 65 µs.

**In short:** on Tokio the new server costs about what the old one did, except `subscribe`. On native it costs 12% to 37% more processor time per operation, and buys a much shorter tail for reads at moderate load.

## Every case

| Shape | Rate | Server | p50_us | p99_us | probe_p50_us | probe_p99_us | server_cpu_percent | server_cpu_us_per_op | server_peak_kib |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cancel | 250 | axum-70ee5b7 | 101,084 (101,081 to 101,084) | 101,268 (101,129 to 101,375) | 28 (27 to 30) | 65 (60 to 69) | 2.45 (2.2 to 2.6) | 97.53 (90 to 105) | 38,012 (37,496 to 38,360) |
| cancel | 250 | turul-native-f4c31c5 | 32.5 (32 to 34) | 100,139 (100,135 to 100,146) | 32.5 (30 to 44) | 65.5 (60 to 70) | 3.15 (3 to 3.2) | 127.5 (119.9 to 130.1) | 23,792 (23,564 to 24,276) |
| cancel | 250 | turul-tokio-f4c31c5 | 101,085 (101,082 to 101,092) | 101,150 (101,137 to 101,987) | 32 (28 to 45) | 67 (65 to 78) | 2.6 (2.5 to 3) | 105 (100 to 120) | 27,958 (27,596 to 28,156) |
| cancel | 440 | axum-70ee5b7 | 101,079 (100,988 to 101,085) | 101,779 (101,105 to 101,961) | 27.5 (27 to 29) | 48 (46 to 49) | 3.2 (3.1 to 3.4) | 73.86 (71 to 76.68) | 58,990 (58,500 to 60,104) |
| cancel | 440 | turul-native-f4c31c5 | 27 (26 to 27) | 100,127 (100,125 to 100,128) | 30 (29 to 30) | 48 (47 to 50) | 3.9 (3.8 to 4) | 88.13 (85.28 to 90.93) | 34,664 (34,412 to 34,852) |
| cancel | 440 | turul-tokio-f4c31c5 | 101,080 (100,990 to 101,087) | 101,814 (101,107 to 102,049) | 28 (27 to 31) | 48 (46 to 51) | 3.4 (3.2 to 3.5) | 76.72 (73.86 to 79.57) | 41,200 (40,852 to 42,028) |
| card | 160000 | axum-70ee5b7 | 18 (18 to 18) | 422.5 (371 to 451) | 25 (25 to 25) | 429.5 (288 to 468) | 148.1 (147.6 to 148.5) | 9.26 (9.23 to 9.28) | 11,274 (10,676 to 11,396) |
| card | 160000 | turul-native-f4c31c5 | 19 (19 to 19) | 27 (26 to 29) | 27 (27 to 27) | 44.5 (37 to 51) | 196.9 (196.2 to 197.1) | 12.3 (12.27 to 12.32) | 11,380 (10,284 to 14,948) |
| card | 160000 | turul-tokio-f4c31c5 | 18 (18 to 18) | 415 (337 to 494) | 26 (25 to 27) | 441 (372 to 476) | 153.4 (152.8 to 153.6) | 9.59 (9.55 to 9.6) | 8,928 (8,592 to 9,136) |
| card | 260000 | axum-70ee5b7 | 19 (18 to 19) | 1,416 (1,322 to 1,701) | 26 (26 to 27) | 495 (482 to 542) | 229.7 (228.5 to 230.5) | 8.835 (8.79 to 8.87) | 11,060 (10,888 to 11,320) |
| card | 260000 | turul-native-f4c31c5 | 19 (19 to 19) | 1,100 (874 to 4,526) | 27 (27 to 28) | 557 (527 to 576) | 299.3 (297.2 to 301) | 11.51 (11.43 to 11.58) | 13,530 (13,004 to 13,908) |
| card | 260000 | turul-tokio-f4c31c5 | 19 (19 to 19) | 1,476 (1,273 to 1,636) | 27 (26 to 29) | 512 (497 to 532) | 237.8 (234.4 to 238.9) | 9.14 (9.01 to 9.19) | 8,966 (8,724 to 9,364) |
| get | 145000 | axum-70ee5b7 | 19 (19 to 19) | 475.5 (277 to 552) | 23 (23 to 23) | 447 (232 to 531) | 151.3 (150.5 to 151.8) | 10.43 (10.38 to 10.47) | 10,852 (10,508 to 11,112) |
| get | 145000 | turul-native-f4c31c5 | 21 (21 to 21) | 28 (27 to 29) | 24 (24 to 25) | 34.5 (32 to 44) | 206.4 (205.5 to 208) | 14.23 (14.17 to 14.34) | 11,676 (10,948 to 13,504) |
| get | 145000 | turul-tokio-f4c31c5 | 20 (19 to 20) | 597.5 (450 to 635) | 24 (23 to 24) | 558.5 (430 to 572) | 159.4 (158.8 to 160.4) | 11 (10.95 to 11.06) | 8,894 (8,600 to 9,044) |
| get | 240000 | axum-70ee5b7 | 21 (21 to 22) | 1,652 (1,489 to 1,784) | 25.5 (25 to 27) | 554.5 (548 to 565) | 256.1 (254.8 to 258.8) | 10.68 (10.61 to 10.78) | 10,908 (10,528 to 11,276) |
| get | 240000 | turul-native-f4c31c5 | 21 (21 to 21) | 1,206 (958 to 8,847) | 23 (23 to 24) | 570 (518 to 650) | 322.4 (320.9 to 324) | 13.43 (13.37 to 13.5) | 16,500 (15,144 to 20,148) |
| get | 240000 | turul-tokio-f4c31c5 | 21 (21 to 21) | 1,553 (1,442 to 1,834) | 25 (24 to 25) | 588.5 (584 to 603) | 258.9 (256.9 to 261.2) | 10.79 (10.7 to 10.89) | 8,852 (8,548 to 9,484) |
| list | 135000 | axum-70ee5b7 | 20 (20 to 20) | 475.5 (240 to 556) | 24 (24 to 24) | 396.5 (201 to 575) | 151.4 (150.9 to 152.1) | 11.21 (11.18 to 11.27) | 11,198 (10,860 to 11,432) |
| list | 135000 | turul-native-f4c31c5 | 22 (22 to 22) | 28 (27 to 30) | 25 (25 to 26) | 34 (33 to 57) | 207.5 (205.8 to 208.9) | 15.37 (15.24 to 15.47) | 11,632 (10,392 to 14,804) |
| list | 135000 | turul-tokio-f4c31c5 | 20 (20 to 20) | 593 (470 to 645) | 24 (24 to 27) | 581 (358 to 625) | 160.4 (159.4 to 161.4) | 11.88 (11.81 to 11.95) | 9,192 (9,024 to 9,368) |
| list | 225000 | axum-70ee5b7 | 21 (21 to 22) | 1,584 (1,440 to 1,833) | 27 (27 to 28) | 594.5 (589 to 601) | 259.4 (257.8 to 262) | 11.53 (11.46 to 11.64) | 11,100 (10,868 to 11,416) |
| list | 225000 | turul-native-f4c31c5 | 22 (21 to 22) | 761 (586 to 809) | 25 (25 to 26) | 506 (465 to 567) | 323 (322.1 to 324) | 14.36 (14.32 to 14.4) | 18,814 (15,488 to 20,704) |
| list | 225000 | turul-tokio-f4c31c5 | 22 (22 to 22) | 1,614 (1,530 to 1,937) | 26 (26 to 26) | 645.5 (634 to 657) | 264.6 (263.4 to 266.6) | 11.77 (11.71 to 11.85) | 9,336 (8,964 to 9,808) |
| send | 20000 | axum-70ee5b7 | 35 (35 to 35) | 37,091 (33,645 to 37,888) | 24.5 (24 to 36) | 25,484 (21,169 to 26,210) | 61 (60.8 to 61.4) | 30.5 (30.38 to 30.69) | 1,790,368 (1,790,096 to 1,790,456) |
| send | 20000 | turul-native-f4c31c5 | 37 (37 to 37) | 24,956 (23,830 to 26,254) | 30 (28 to 36) | 14,858 (13,738 to 15,752) | 74.4 (74.1 to 74.8) | 37.19 (37.06 to 37.38) | 1,338,846 (1,338,580 to 1,338,972) |
| send | 20000 | turul-tokio-f4c31c5 | 34 (34 to 35) | 24,379 (22,990 to 25,281) | 24 (24 to 26) | 14,249 (13,120 to 15,494) | 60.95 (60.5 to 61.5) | 30.47 (30.25 to 30.75) | 1,337,160 (1,336,928 to 1,337,464) |
| send | 40000 | axum-70ee5b7 | 35 (35 to 35) | 140,896 (136,852 to 144,287) | 25.5 (25 to 26) | 95,662 (92,370 to 101,543) | 122.9 (121.9 to 123.6) | 30.72 (30.47 to 30.91) | 3,570,362 (3,570,188 to 3,570,584) |
| send | 40000 | turul-native-f4c31c5 | 37 (36 to 37) | 107,011 (102,614 to 123,880) | 30 (29 to 31) | 70,524 (68,543 to 71,864) | 144.7 (142.9 to 145.8) | 36.17 (35.72 to 36.44) | 2,668,104 (2,668,016 to 2,668,252) |
| send | 40000 | turul-tokio-f4c31c5 | 34 (34 to 34) | 104,432 (99,965 to 108,050) | 25 (24 to 26) | 68,576 (65,783 to 69,474) | 120.7 (120.4 to 121.2) | 30.18 (30.09 to 30.31) | 2,666,134 (2,665,888 to 2,666,324) |
| send-jsonrpc | 20000 | axum-70ee5b7 | 38 (38 to 38) | 38,906 (38,131 to 39,378) | 25 (24 to 27) | 25,970 (25,614 to 27,043) | 66.5 (66 to 66.8) | 33.25 (33 to 33.38) | 1,792,624 (1,792,408 to 1,792,704) |
| send-jsonrpc | 20000 | turul-native-f4c31c5 | 42 (42 to 42) | 25,982 (24,926 to 29,571) | 30 (29 to 34) | 15,124 (14,160 to 15,826) | 83.55 (82.9 to 83.9) | 41.78 (41.44 to 41.94) | 1,342,048 (1,341,724 to 1,342,212) |
| send-jsonrpc | 20000 | turul-tokio-f4c31c5 | 39 (39 to 39) | 25,957 (25,214 to 27,099) | 25 (24 to 30) | 14,149 (13,505 to 15,095) | 69.15 (68.9 to 70) | 34.59 (34.44 to 35) | 1,340,910 (1,340,664 to 1,341,184) |
| send-jsonrpc | 38000 | axum-70ee5b7 | 38 (38 to 38) | 143,492 (141,491 to 146,884) | 26 (25 to 28) | 97,166 (94,724 to 100,552) | 127.7 (126.8 to 128.9) | 33.61 (33.36 to 33.91) | 3,414,580 (3,414,252 to 3,414,816) |
| send-jsonrpc | 38000 | turul-native-f4c31c5 | 42 (41 to 42) | 108,292 (103,719 to 111,315) | 30 (30 to 32) | 68,882 (66,674 to 71,862) | 155.9 (154.4 to 156.4) | 41.02 (40.63 to 41.15) | 2,556,896 (2,556,264 to 2,563,064) |
| send-jsonrpc | 38000 | turul-tokio-f4c31c5 | 38 (38 to 38) | 110,684 (105,590 to 115,585) | 26 (25 to 28) | 68,812 (66,627 to 71,706) | 130.8 (130.5 to 131.6) | 34.41 (34.34 to 34.64) | 2,557,434 (2,557,248 to 2,557,544) |
| stream | 700 | axum-70ee5b7 | 136 (134 to 136) | 40,196 (226 to 40,426) | 29 (28 to 30) | 58.5 (57 to 61) | 14.6 (14.4 to 14.9) | 208.9 (205.4 to 212.5) | 307,242 (307,112 to 307,304) |
| stream | 700 | axum-70ee5b7-nodelay | 133 (132 to 134) | 169 (167 to 172) | 29 (28 to 29) | 58 (55 to 60) | 14.8 (14.6 to 14.9) | 210.7 (208.9 to 212.5) | 307,862 (307,536 to 308,108) |
| stream | 700 | turul-native-f4c31c5 | 108 (107 to 109) | 152 (142 to 159) | 38 (37 to 41) | 63 (61 to 68) | 17.2 (17.1 to 17.5) | 246.4 (244.6 to 250) | 290,956 (290,776 to 291,072) |
| stream | 700 | turul-tokio-f4c31c5 | 130 (129 to 130) | 166.5 (164 to 169) | 36 (35 to 36) | 64 (59 to 69) | 14.4 (14.1 to 14.5) | 205.4 (201.8 to 207.1) | 289,686 (289,524 to 289,852) |
| stream | 1200 | axum-70ee5b7 | 133 (132 to 134) | 41,242 (40,974 to 41,419) | 28 (27 to 30) | 58.5 (57 to 64) | 24.9 (24.4 to 25) | 207.3 (203.1 to 208.3) | 520,764 (520,664 to 520,816) |
| stream | 1200 | axum-70ee5b7-nodelay | 131 (130 to 131) | 162 (159 to 164) | 27.5 (27 to 29) | 58 (55 to 61) | 24.95 (24.8 to 25.2) | 207.8 (206.2 to 210.4) | 521,570 (521,336 to 521,672) |
| stream | 1200 | turul-native-f4c31c5 | 107 (105 to 108) | 154 (145 to 162) | 38 (37 to 40) | 72 (70 to 80) | 28.45 (28.2 to 28.7) | 237 (235.4 to 239.6) | 493,042 (492,932 to 493,068) |
| stream | 1200 | turul-tokio-f4c31c5 | 129 (128 to 129) | 160 (157 to 161) | 36 (35 to 38) | 67 (65 to 77) | 23.6 (23.1 to 23.9) | 196.9 (192.7 to 199) | 491,600 (491,480 to 491,772) |
| subscribe | 6400 | axum-70ee5b7 | 160 (159 to 164) | 266 (260 to 279) | 52 (46 to 57) | 80 (79 to 82) | 5.85 (5.8 to 6) | 9.08 (8.98 to 9.38) | 14,378 (14,188 to 14,772) |
| subscribe | 6400 | axum-70ee5b7-nodelay | 160 (157 to 167) | 260 (256 to 283) | 50.5 (48 to 57) | 80 (79 to 84) | 5.8 (5.5 to 5.9) | 8.98 (8.59 to 9.18) | 14,976 (14,704 to 15,308) |
| subscribe | 6400 | turul-native-f4c31c5 | 176 (173 to 178) | 302 (299 to 307) | 39 (36 to 44) | 81.5 (79 to 84) | 7.45 (7.2 to 7.8) | 11.62 (11.33 to 12.11) | 14,270 (13,772 to 14,724) |
| subscribe | 6400 | turul-tokio-f4c31c5 | 162 (159 to 169) | 267 (260 to 286) | 48 (47 to 55) | 81 (79 to 85) | 6.5 (6.4 to 6.8) | 10.16 (9.96 to 10.55) | 13,338 (12,956 to 13,632) |

## Streams at rates that need `TCP_NODELAY`, new servers

| Shape | Rate | Server | p50_us | p99_us | probe_p50_us | probe_p99_us | server_cpu_percent | server_cpu_us_per_op | server_peak_kib |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| stream | 3500 | axum-70ee5b7-nodelay | 128 (127 to 129) | 184.5 (168 to 195) | 31 (30 to 33) | 64.5 (62 to 68) | 71.5 (70.8 to 71.9) | 204.3 (202.1 to 205.4) | 1,511,098 (1,510,844 to 1,511,308) |
| stream | 3500 | turul-native-f4c31c5 | 104 (103 to 105) | 166 (162 to 173) | 45.5 (44 to 50) | 102 (83 to 116) | 80.45 (80 to 80.8) | 229.8 (228.6 to 230.7) | 1,429,526 (1,429,460 to 1,429,656) |
| stream | 3500 | turul-tokio-f4c31c5 | 127 (126 to 128) | 165.5 (160 to 172) | 44.5 (43 to 47) | 93 (78 to 111) | 67.15 (66.8 to 67.6) | 192 (190.7 to 193.2) | 1,427,616 (1,427,436 to 1,427,724) |
| stream | 7000 | axum-70ee5b7-nodelay | 124.5 (123 to 125) | 26,330 (22,181 to 27,356) | 36 (31 to 41) | 2,612 (1,654 to 3,643) | 144.1 (142.1 to 144.5) | 206 (203 to 206.4) | 3,011,022 (3,010,720 to 3,011,348) |
| stream | 7000 | turul-native-f4c31c5 | 101.5 (101 to 102) | 18,400 (16,175 to 24,279) | 46 (45 to 53) | 1,558 (484 to 2,702) | 160.9 (159.5 to 161.4) | 229.7 (227.9 to 230.5) | 2,848,730 (2,848,552 to 2,849,080) |
| stream | 7000 | turul-tokio-f4c31c5 | 126 (125 to 127) | 17,976 (17,106 to 23,737) | 43 (42 to 45) | 417 (341 to 1,854) | 136.9 (133.5 to 140.4) | 195.5 (190.7 to 200.5) | 2,846,256 (2,846,068 to 2,846,520) |

# The in-memory store: cleanup and fast streams

On 2026-12-30, turul-rt 7cf613c, turul-a2a before (54a2e39) and after, run alternately, medians of ten runs (`store-sweep.tsv`, `store-sweep.held`). Retention off was measured at 4f167de and retention on at 5124601; the change between them runs only with retention on. p99 is in microseconds, native / Tokio.

| Streams a second | Retention | p99 before | p99 after | Rate kept after (runs of 10, native / Tokio) |
| ---: | --- | ---: | ---: | --- |
| 3500 | off | 192 / 188 | 153 / 157 | 10 / 10 |
| 7000 | off | 19,599 / 18,536 | 154 / 160 | 10 / 10 |
| 3500 | 2 s | 34,248 / 33,875 | 7,810 / 6,748 | 10 / 10 |
| 7000 | 2 s | 1,325,310 / 922,537 (rate not kept) | 69,208 / 59,716 | 8 / 10 |

- **The stall at 7000 a second with retention off is gone, and the store's maps were the cause.** The store now keeps tasks, events and counters in `IndexMap`s where it used `HashMap`s. A build with only the other change of that day, to the stream's poll timer, still had a p99 of 18 to 23 ms in five runs. Why the `HashMap`s stalled at that rate is not identified.
- **Retention costs much less, and still costs.** A cleanup now holds a write lock for at most 16 rows and frees expired tasks outside it. At 3500 a second p99 is still about 40 times that with retention off; at 7000 the server is at the edge of the rate.
- **An ordered map is not an option for these maps.** A first version used `BTreeMap`, to resume a sweep by key: its string comparisons under the write locks took the server from 228 to 650 µs of CPU for each stream and capped it near 2,450 streams a second.

# Memory and p99 of fast streams (before the change above)

On 2026-12-30, turul-a2a 320398e with turul-rt 7cf613c, the in-memory store, medians of ten runs (`store-growth.tsv`, and `store-growth.held` for what the store held at the end). Both backends; p99 in microseconds. Run length sets how many tasks the store ends with, so a rate and an amount stored can be told apart.

| Streams a second | Measured seconds | Tasks held | Peak MiB | p99 native | p99 Tokio |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 3500 | 8 | 35,001 | 1,395 | 163 | 162 |
| 7000 | 3 | 35,001 | 1,395 | 12,524 | 12,156 |
| 3500 | 18 | 70,001 | 2,781 | 160 | 158 |
| 7000 | 8 | 70,001 | 2,781 | 18,393 | 17,041 |
| 3500, bounded | 8 | about 5,500 | 337 | 34,084 | 33,499 |

- **Memory is what the store holds:** about 40 KiB for each stream of sixteen artifacts, on either backend.
- **The p99 at 7000 a second comes with the rate, not the amount stored:** 3500 a second keeps a p99 of 160 µs while holding 70,000 tasks. At 7000, holding twice as many raises it from about 12 to 18 ms. What stalls at 7000 is not identified.
- **Expiring old tasks and events costs more than keeping them:** with a two-second retention the peak memory falls to a quarter and the p99 rises to 34 ms. At 7000 a second a bounded server did not keep the rate.

# Tokio baselines

The released axum server (revision 70ee5b7) on Tokio, before the move to turul-rt and turul-http, on 2026-12-29. Every case ran ten times and none was refused. Each cell is the median of the ten runs, with the lowest and highest beside it. The `.tsv` files hold the runs, the `.env` files the machine and revisions. The parent directory's README describes the method.

What to know when comparing:

- **Streams:** the released server leaves `TCP_NODELAY` off. The `nodelay` server differs only in that option. Compare a new server that sets it with the `nodelay` rows.
- **Sends:** the p99 shows the pauses of the in-memory store as it grows, not the transport. They reach the status probe too.
- **Cancel:** the time is one wait of 100 ms between looks at the task.
- **Client:** these runs measure the server. The client has not been measured.

## All shapes

| Shape | Rate | Server | p50_us | p99_us | probe_p50_us | probe_p99_us | server_cpu_percent | server_cpu_us_per_op | server_peak_kib |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| cancel | 250 | axum-70ee5b7 | 101,084 (101,082 to 101,089) | 101,222 (101,137 to 101,543) | 29 (28 to 42) | 66.5 (61 to 70) | 2.5 (2.4 to 2.6) | 100 (95 to 105) | 38,706 (38,200 to 39,208) |
| cancel | 440 | axum-70ee5b7 | 101,072 (101,053 to 101,101) | 101,372 (101,143 to 102,050) | 28 (27 to 29) | 49 (45 to 54) | 3.2 (3 to 3.2) | 73.86 (68.18 to 73.86) | 59,600 (58,920 to 60,576) |
| card | 160000 | axum-70ee5b7 | 18 (18 to 18) | 378.5 (326 to 407) | 25 (25 to 25) | 334.5 (305 to 427) | 147.6 (147.1 to 148.2) | 9.225 (9.2 to 9.27) | 11,598 (11,200 to 12,248) |
| card | 260000 | axum-70ee5b7 | 19 (18 to 19) | 1,372 (1,215 to 1,742) | 26 (26 to 27) | 505 (471 to 542) | 228.7 (225.5 to 230) | 8.795 (8.67 to 8.85) | 11,712 (11,196 to 12,216) |
| get | 145000 | axum-70ee5b7 | 19 (19 to 19) | 475 (386 to 510) | 23 (23 to 24) | 464 (379 to 540) | 150.9 (150.2 to 151.6) | 10.41 (10.36 to 10.46) | 11,494 (11,136 to 11,984) |
| get | 240000 | axum-70ee5b7 | 21 (21 to 21) | 1,626 (1,415 to 1,804) | 26 (25 to 27) | 549 (542 to 553) | 256.2 (254 to 257.2) | 10.68 (10.58 to 10.72) | 11,672 (11,416 to 11,936) |
| list | 135000 | axum-70ee5b7 | 20 (20 to 20) | 469 (88 to 518) | 24 (24 to 24) | 420.5 (83 to 517) | 151 (150.4 to 151.8) | 11.19 (11.14 to 11.24) | 11,922 (11,408 to 12,176) |
| list | 225000 | axum-70ee5b7 | 21 (21 to 21) | 1,464 (1,345 to 1,679) | 27 (26 to 27) | 588 (584 to 592) | 258.5 (257.5 to 259.6) | 11.49 (11.44 to 11.54) | 11,964 (11,216 to 12,328) |
| send | 20000 | axum-70ee5b7 | 35 (35 to 35) | 38,912 (38,166 to 39,474) | 25 (24 to 26) | 27,090 (25,982 to 28,374) | 61.5 (60.9 to 61.6) | 30.75 (30.44 to 30.81) | 1,791,062 (1,790,796 to 1,791,320) |
| send | 40000 | axum-70ee5b7 | 35 (35 to 35) | 146,355 (142,792 to 150,936) | 26 (25 to 26) | 101,630 (98,273 to 107,874) | 123 (122.4 to 123.4) | 30.77 (30.59 to 30.84) | 3,571,114 (3,570,656 to 3,571,228) |
| send-jsonrpc | 20000 | axum-70ee5b7 | 38 (38 to 38) | 40,069 (38,732 to 40,636) | 25 (25 to 28) | 26,644 (25,559 to 28,233) | 66.4 (66.1 to 67) | 33.19 (33.06 to 33.5) | 1,793,290 (1,792,920 to 1,793,664) |
| send-jsonrpc | 38000 | axum-70ee5b7 | 38 (38 to 38) | 149,176 (145,770 to 153,348) | 26 (25 to 29) | 102,304 (100,377 to 110,186) | 128.5 (127.9 to 129.1) | 33.82 (33.65 to 33.98) | 3,415,310 (3,414,536 to 3,415,524) |
| stream | 700 | axum-70ee5b7 | 135 (135 to 136) | 40,184 (193 to 40,499) | 29 (28 to 30) | 59.5 (57 to 62) | 14.6 (14.4 to 14.9) | 208.9 (205.4 to 212.5) | 307,862 (307,688 to 308,096) |
| stream | 700 | axum-70ee5b7-nodelay | 133 (133 to 134) | 167.5 (164 to 170) | 29 (28 to 30) | 58 (57 to 60) | 14.8 (14.6 to 14.9) | 210.7 (208.9 to 212.5) | 308,152 (307,892 to 308,312) |
| stream | 1200 | axum-70ee5b7 | 132 (132 to 133) | 41,294 (40,948 to 41,510) | 28 (27 to 29) | 58 (56 to 61) | 24.6 (24.2 to 24.9) | 205.2 (202.1 to 207.2) | 521,498 (521,160 to 521,600) |
| stream | 1200 | axum-70ee5b7-nodelay | 130 (129 to 131) | 159.5 (155 to 161) | 28 (27 to 29) | 57.5 (55 to 60) | 24.9 (24.6 to 25.1) | 207.3 (205.2 to 209.4) | 521,686 (521,232 to 521,820) |
| subscribe | 6400 | axum-70ee5b7 | 160 (158 to 165) | 263 (258 to 281) | 53 (47 to 56) | 79 (79 to 81) | 5.9 (5.6 to 5.9) | 9.18 (8.79 to 9.18) | 15,068 (14,764 to 15,416) |
| subscribe | 6400 | axum-70ee5b7-nodelay | 160.5 (157 to 169) | 263.5 (258 to 285) | 56.5 (48 to 58) | 80 (79 to 88) | 5.8 (5.6 to 5.9) | 8.98 (8.79 to 9.18) | 15,306 (14,560 to 15,528) |

## Streams at rates that need `TCP_NODELAY`

| Shape | Rate | Server | p50_us | p99_us | probe_p50_us | probe_p99_us | server_cpu_percent | server_cpu_us_per_op | server_peak_kib |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| stream | 3500 | axum-70ee5b7-nodelay | 128 (127 to 129) | 335.5 (230 to 343) | 35 (31 to 45) | 71 (67 to 128) | 71.5 (71.1 to 72.2) | 204.3 (203.2 to 206.4) | 1,511,340 (1,511,032 to 1,511,452) |
| stream | 7000 | axum-70ee5b7-nodelay | 124 (124 to 125) | 28,312 (27,015 to 29,381) | 36.5 (33 to 43) | 4,232 (3,285 to 4,510) | 144.2 (143.4 to 145.2) | 206.1 (204.8 to 207.5) | 3,011,182 (3,010,820 to 3,011,384) |

## The same reads offered by `oha`

`get` at the same rates on 64 connections, three runs of 10 s each with `--latency-correction`, without the status probe. Median of the three:

| Rate | Tool | Achieved | p50_us | p99_us |
| ---: | --- | ---: | ---: | ---: |
| 145000 | `oha` | 144,975 | 328 | 805 |
| 145000 | `a2a-load` | 145,000 | 19 | 475 |
| 240000 | `oha` | 239,967 | 632 | 1,400 |
| 240000 | `a2a-load` | 240,000 | 21 | 1,626 |

The two agree on the rate and not on the median, so compare latencies only between runs of one tool.
