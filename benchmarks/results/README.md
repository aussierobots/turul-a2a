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
