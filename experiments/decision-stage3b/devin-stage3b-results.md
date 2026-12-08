# Stage 3b: optimized pure-Rust unified decision engine

## Artifact sizes

| arm | total MB | exact total bytes | backbone MB | head MB |
|---|---:|---:|---:|---:|
| W4E8 + SetDecisionHead | 6.23 | 6231328 | 6.15 | 0.08 |
| W4E4 + SetDecisionHead | 4.96 | 4955824 | 4.88 | 0.08 |
| orig8m + SetDecisionHead | 8.50 | 8498080 | 8.42 | 0.08 |
| production both | 39.25 | 39249491 |  |  |

## Real-time latency on eval-dev-v4 (100 cases; model-only ms)

| model | arm | p50 | p95 | p99 | LM p50 | head p50 | admitted p50 | trie nodes p50 | engine+model p50 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| W4E8 + SetDecisionHead | trie-192 | 14.10 | 26.20 | 28.15 | 12.40 | 1.64 | 138.00 | 192.00 | 17.97 |
| W4E8 + SetDecisionHead | trie-256 | 14.00 | 27.52 | 34.23 | 12.33 | 1.65 | 189.00 | 256.00 | 17.78 |
| W4E8 + SetDecisionHead | trie-384 | 16.05 | 34.85 | 44.51 | 14.20 | 1.65 | 277.00 | 334.00 | 19.56 |
| W4E8 + SetDecisionHead | trie-512 | 15.87 | 39.79 | 55.28 | 14.17 | 1.64 | 295.00 | 334.00 | 19.61 |
| W4E8 + SetDecisionHead | both-input-path | 4.25 | 13.70 | 18.22 | - | - | - | - | 6.97 |
| W4E8 + SetDecisionHead | both | 69.51 | 150.85 | 209.73 | - | - | - | - | 72.88 |
| W4E4 + SetDecisionHead | trie-192 | 14.37 | 26.88 | 29.60 | 12.69 | 1.64 | 138.00 | 192.00 | 18.58 |
| W4E4 + SetDecisionHead | trie-256 | 15.33 | 29.88 | 36.79 | 13.63 | 1.64 | 189.00 | 256.00 | 19.36 |
| W4E4 + SetDecisionHead | trie-384 | 17.54 | 39.01 | 48.30 | 15.68 | 1.64 | 277.00 | 334.00 | 21.23 |
| W4E4 + SetDecisionHead | trie-512 | 17.23 | 43.74 | 59.67 | 15.47 | 1.65 | 295.00 | 334.00 | 21.10 |
| W4E4 + SetDecisionHead | both-input-path | 4.29 | 13.84 | 18.24 | - | - | - | - | 7.19 |
| W4E4 + SetDecisionHead | both | 66.95 | 148.85 | 198.43 | - | - | - | - | 71.38 |
| orig8m + SetDecisionHead | trie-192 | 7.28 | 16.52 | 19.91 | 5.62 | 1.65 | 138.00 | 192.00 | 11.52 |
| orig8m + SetDecisionHead | trie-256 | 8.54 | 19.67 | 24.39 | 6.74 | 1.65 | 189.00 | 256.00 | 13.53 |
| orig8m + SetDecisionHead | trie-384 | 11.48 | 32.45 | 40.30 | 9.77 | 1.65 | 277.00 | 334.00 | 16.00 |
| orig8m + SetDecisionHead | trie-512 | 10.25 | 32.66 | 50.59 | 8.56 | 1.65 | 295.00 | 334.00 | 15.07 |
| orig8m + SetDecisionHead | both-input-path | 4.31 | 13.74 | 18.16 | - | - | - | - | 6.93 |
| orig8m + SetDecisionHead | both | 69.17 | 152.17 | 202.25 | - | - | - | - | 72.70 |

## holdout-387: adaptive page-1, exact adaptive-strip KySS, and pruning safety

| model | arm | top-1 | adaptive page-1 | KySS | pages | pruned | exact gold pruned | normalized gold pruned |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| W4E8 + SetDecisionHead | trie-192-prune-off | 62.3% | 76.2% | 0.2058 | 1366 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-192-a001 | 62.3% | 76.2% | 0.2134 | 1305 | 1967 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-192-a002 | 62.3% | 76.2% | 0.2160 | 1285 | 3243 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-256-prune-off | 63.8% | 77.8% | 0.2611 | 1002 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-256-a001 | 63.8% | 77.8% | 0.2650 | 982 | 2524 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-256-a002 | 63.8% | 77.8% | 0.2664 | 975 | 3928 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-384-prune-off | 63.8% | 78.3% | 0.2821 | 901 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-384-a001 | 63.8% | 78.3% | 0.2821 | 901 | 3344 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-384-a002 | 63.8% | 78.3% | 0.2843 | 891 | 4926 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-512-prune-off | 63.8% | 78.0% | 0.3020 | 818 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-512-a001 | 63.8% | 78.0% | 0.3023 | 817 | 3698 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-512-a002 | 63.8% | 78.0% | 0.3039 | 811 | 5326 | 0 | 5 |
| W4E8 + SetDecisionHead | both | 63.6% | 79.3% | 0.2776 | 921 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-prune-off | 62.5% | 76.0% | 0.2063 | 1362 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-a001 | 62.5% | 76.0% | 0.2198 | 1260 | 6555 | 1 | 3 |
| W4E4 + SetDecisionHead | trie-192-a002 | 62.5% | 76.0% | 0.2261 | 1215 | 9984 | 1 | 5 |
| W4E4 + SetDecisionHead | trie-256-prune-off | 63.6% | 77.8% | 0.2611 | 1002 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-256-a001 | 63.6% | 77.8% | 0.2737 | 942 | 6803 | 1 | 3 |
| W4E4 + SetDecisionHead | trie-256-a002 | 63.6% | 77.8% | 0.2813 | 907 | 10446 | 1 | 5 |
| W4E4 + SetDecisionHead | trie-384-prune-off | 63.6% | 77.8% | 0.2821 | 901 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-384-a001 | 63.6% | 77.8% | 0.2900 | 869 | 7477 | 1 | 4 |
| W4E4 + SetDecisionHead | trie-384-a002 | 63.6% | 77.8% | 0.2963 | 843 | 11067 | 1 | 5 |
| W4E4 + SetDecisionHead | trie-512-prune-off | 63.3% | 77.8% | 0.3031 | 814 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-512-a001 | 63.3% | 77.8% | 0.3100 | 790 | 7819 | 1 | 4 |
| W4E4 + SetDecisionHead | trie-512-a002 | 63.3% | 77.8% | 0.3170 | 765 | 11521 | 1 | 5 |
| W4E4 + SetDecisionHead | both | 63.6% | 79.3% | 0.2776 | 921 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-prune-off | 59.2% | 74.2% | 0.1969 | 1444 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-a001 | 59.2% | 74.2% | 0.2158 | 1294 | 6733 | 2 | 3 |
| orig8m + SetDecisionHead | trie-192-a002 | 59.2% | 74.2% | 0.2158 | 1294 | 6733 | 2 | 3 |
| orig8m + SetDecisionHead | trie-256-prune-off | 59.7% | 75.7% | 0.2421 | 1108 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-a001 | 59.7% | 75.7% | 0.2565 | 1032 | 7367 | 2 | 4 |
| orig8m + SetDecisionHead | trie-256-a002 | 59.7% | 75.7% | 0.2565 | 1032 | 7367 | 2 | 4 |
| orig8m + SetDecisionHead | trie-384-prune-off | 60.2% | 76.0% | 0.2603 | 1006 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-a001 | 60.2% | 76.0% | 0.2705 | 960 | 8463 | 2 | 4 |
| orig8m + SetDecisionHead | trie-384-a002 | 60.2% | 76.0% | 0.2705 | 960 | 8463 | 2 | 4 |
| orig8m + SetDecisionHead | trie-512-prune-off | 59.9% | 75.2% | 0.2783 | 918 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-a001 | 59.9% | 75.2% | 0.2906 | 874 | 8777 | 4 | 6 |
| orig8m + SetDecisionHead | trie-512-a002 | 59.9% | 75.2% | 0.2906 | 874 | 8777 | 4 | 6 |
| orig8m + SetDecisionHead | both | 63.6% | 79.3% | 0.2776 | 921 | 0 | 0 | 0 |

## v30-test-320: adaptive page-1, exact adaptive-strip KySS, and pruning safety

| model | arm | top-1 | adaptive page-1 | KySS | pages | pruned | exact gold pruned | normalized gold pruned |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| W4E8 + SetDecisionHead | trie-192-prune-off | 77.5% | 84.1% | 0.2742 | 757 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-192-a001 | 77.5% | 84.1% | 0.2782 | 742 | 2787 | 0 | 5 |
| W4E8 + SetDecisionHead | trie-192-a002 | 77.5% | 84.1% | 0.2809 | 732 | 4368 | 0 | 6 |
| W4E8 + SetDecisionHead | trie-256-prune-off | 77.5% | 83.4% | 0.2829 | 725 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-256-a001 | 77.5% | 83.4% | 0.2892 | 703 | 3586 | 0 | 4 |
| W4E8 + SetDecisionHead | trie-256-a002 | 77.5% | 83.4% | 0.2909 | 697 | 5523 | 0 | 7 |
| W4E8 + SetDecisionHead | trie-384-prune-off | 77.5% | 83.4% | 0.2901 | 700 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-384-a001 | 77.5% | 83.4% | 0.2989 | 671 | 4560 | 0 | 4 |
| W4E8 + SetDecisionHead | trie-384-a002 | 77.5% | 83.4% | 0.3004 | 666 | 6778 | 0 | 7 |
| W4E8 + SetDecisionHead | trie-512-prune-off | 77.5% | 84.1% | 0.3450 | 543 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-512-a001 | 77.5% | 84.1% | 0.3450 | 543 | 4908 | 0 | 4 |
| W4E8 + SetDecisionHead | trie-512-a002 | 77.5% | 84.1% | 0.3454 | 542 | 7273 | 0 | 7 |
| W4E8 + SetDecisionHead | both | 80.3% | 85.9% | 0.3548 | 520 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-prune-off | 75.9% | 84.1% | 0.2703 | 772 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-a001 | 75.9% | 84.1% | 0.2771 | 746 | 4003 | 0 | 7 |
| W4E4 + SetDecisionHead | trie-192-a002 | 75.9% | 84.1% | 0.2646 | 795 | 5796 | 1 | 9 |
| W4E4 + SetDecisionHead | trie-256-prune-off | 75.6% | 83.8% | 0.2769 | 747 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-256-a001 | 75.6% | 83.8% | 0.2843 | 720 | 4916 | 0 | 9 |
| W4E4 + SetDecisionHead | trie-256-a002 | 75.6% | 83.8% | 0.2721 | 765 | 7013 | 1 | 11 |
| W4E4 + SetDecisionHead | trie-384-prune-off | 75.9% | 83.8% | 0.2863 | 713 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-384-a001 | 75.9% | 83.8% | 0.2964 | 679 | 5884 | 0 | 8 |
| W4E4 + SetDecisionHead | trie-384-a002 | 75.9% | 83.8% | 0.2973 | 676 | 8257 | 0 | 11 |
| W4E4 + SetDecisionHead | trie-512-prune-off | 75.9% | 84.1% | 0.3429 | 548 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-512-a001 | 75.9% | 84.1% | 0.3429 | 548 | 6229 | 0 | 8 |
| W4E4 + SetDecisionHead | trie-512-a002 | 75.9% | 84.1% | 0.3174 | 615 | 8795 | 1 | 12 |
| W4E4 + SetDecisionHead | both | 80.3% | 85.9% | 0.3548 | 520 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-prune-off | 78.8% | 85.9% | 0.2779 | 743 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-a001 | 78.8% | 85.9% | 0.2860 | 714 | 4435 | 0 | 7 |
| orig8m + SetDecisionHead | trie-192-a002 | 78.8% | 85.9% | 0.2860 | 714 | 4435 | 0 | 7 |
| orig8m + SetDecisionHead | trie-256-prune-off | 78.8% | 86.2% | 0.2904 | 699 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-a001 | 78.8% | 86.2% | 0.3001 | 667 | 5455 | 0 | 8 |
| orig8m + SetDecisionHead | trie-256-a002 | 78.8% | 86.2% | 0.3001 | 667 | 5455 | 0 | 8 |
| orig8m + SetDecisionHead | trie-384-prune-off | 78.8% | 85.9% | 0.2998 | 668 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-a001 | 78.8% | 85.9% | 0.3112 | 633 | 6505 | 0 | 8 |
| orig8m + SetDecisionHead | trie-384-a002 | 78.8% | 85.9% | 0.3112 | 633 | 6505 | 0 | 8 |
| orig8m + SetDecisionHead | trie-512-prune-off | 78.4% | 85.9% | 0.3531 | 524 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-a001 | 78.4% | 85.9% | 0.3531 | 524 | 6847 | 0 | 8 |
| orig8m + SetDecisionHead | trie-512-a002 | 78.4% | 85.9% | 0.3531 | 524 | 6847 | 0 | 8 |
| orig8m + SetDecisionHead | both | 80.3% | 85.9% | 0.3548 | 520 | 0 | 0 | 0 |

## user-v4-50: adaptive page-1, exact adaptive-strip KySS, and pruning safety

| model | arm | top-1 | adaptive page-1 | KySS | pages | pruned | exact gold pruned | normalized gold pruned |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| W4E8 + SetDecisionHead | trie-192-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-192-a001 | 56.0% | 62.0% | 0.2692 | 95 | 686 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-192-a002 | 56.0% | 62.0% | 0.2692 | 95 | 947 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-256-prune-off | 56.0% | 60.0% | 0.2672 | 96 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-256-a001 | 56.0% | 60.0% | 0.2672 | 96 | 912 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-256-a002 | 56.0% | 60.0% | 0.2672 | 96 | 1216 | 0 | 2 |
| W4E8 + SetDecisionHead | trie-384-prune-off | 56.0% | 60.0% | 0.2672 | 96 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-384-a001 | 56.0% | 60.0% | 0.2672 | 96 | 1254 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-384-a002 | 56.0% | 60.0% | 0.2672 | 96 | 1707 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-512-prune-off | 56.0% | 60.0% | 0.2672 | 96 | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-512-a001 | 56.0% | 60.0% | 0.2672 | 96 | 1454 | 0 | 3 |
| W4E8 + SetDecisionHead | trie-512-a002 | 56.0% | 60.0% | 0.2672 | 96 | 1974 | 0 | 3 |
| W4E8 + SetDecisionHead | both | 60.0% | 62.0% | 0.2318 | 116 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-a001 | 56.0% | 62.0% | 0.2692 | 95 | 597 | 0 | 1 |
| W4E4 + SetDecisionHead | trie-192-a002 | 56.0% | 62.0% | 0.2692 | 95 | 889 | 0 | 2 |
| W4E4 + SetDecisionHead | trie-256-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-256-a001 | 56.0% | 62.0% | 0.2692 | 95 | 802 | 0 | 1 |
| W4E4 + SetDecisionHead | trie-256-a002 | 56.0% | 62.0% | 0.2692 | 95 | 1131 | 0 | 1 |
| W4E4 + SetDecisionHead | trie-384-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-384-a001 | 56.0% | 62.0% | 0.2692 | 95 | 1099 | 0 | 2 |
| W4E4 + SetDecisionHead | trie-384-a002 | 56.0% | 62.0% | 0.2692 | 95 | 1545 | 0 | 2 |
| W4E4 + SetDecisionHead | trie-512-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-512-a001 | 56.0% | 62.0% | 0.2692 | 95 | 1262 | 0 | 2 |
| W4E4 + SetDecisionHead | trie-512-a002 | 56.0% | 62.0% | 0.2692 | 95 | 1792 | 0 | 2 |
| W4E4 + SetDecisionHead | both | 60.0% | 62.0% | 0.2318 | 116 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-prune-off | 56.0% | 62.0% | 0.2692 | 95 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-a001 | 56.0% | 62.0% | 0.2692 | 95 | 460 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-a002 | 56.0% | 62.0% | 0.2692 | 95 | 460 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-prune-off | 56.0% | 60.0% | 0.2652 | 97 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-a001 | 56.0% | 60.0% | 0.2652 | 97 | 623 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-a002 | 56.0% | 60.0% | 0.2652 | 97 | 623 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-prune-off | 56.0% | 60.0% | 0.2652 | 97 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-a001 | 56.0% | 60.0% | 0.2652 | 97 | 862 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-a002 | 56.0% | 60.0% | 0.2652 | 97 | 862 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-prune-off | 56.0% | 60.0% | 0.2652 | 97 | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-a001 | 56.0% | 60.0% | 0.2652 | 97 | 965 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-a002 | 56.0% | 60.0% | 0.2652 | 97 | 965 | 0 | 0 |
| orig8m + SetDecisionHead | both | 60.0% | 62.0% | 0.2318 | 116 | 0 | 0 | 0 |

## Frozen-set pruning totals (757 rows)

| model | arm | exact gold pruned | normalized gold pruned | total candidates pruned |
|---|---|---:|---:|---:|
| W4E8 + SetDecisionHead | trie-192-a001 | 0 | 9 | 5440 |
| W4E8 + SetDecisionHead | trie-192-a002 | 0 | 11 | 8558 |
| W4E8 + SetDecisionHead | trie-192-prune-off | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-256-a001 | 0 | 8 | 7022 |
| W4E8 + SetDecisionHead | trie-256-a002 | 0 | 12 | 10667 |
| W4E8 + SetDecisionHead | trie-256-prune-off | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-384-a001 | 0 | 9 | 9158 |
| W4E8 + SetDecisionHead | trie-384-a002 | 0 | 13 | 13411 |
| W4E8 + SetDecisionHead | trie-384-prune-off | 0 | 0 | 0 |
| W4E8 + SetDecisionHead | trie-512-a001 | 0 | 10 | 10060 |
| W4E8 + SetDecisionHead | trie-512-a002 | 0 | 15 | 14573 |
| W4E8 + SetDecisionHead | trie-512-prune-off | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-192-a001 | 1 | 11 | 11155 |
| W4E4 + SetDecisionHead | trie-192-a002 | 2 | 16 | 16669 |
| W4E4 + SetDecisionHead | trie-192-prune-off | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-256-a001 | 1 | 13 | 12521 |
| W4E4 + SetDecisionHead | trie-256-a002 | 2 | 17 | 18590 |
| W4E4 + SetDecisionHead | trie-256-prune-off | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-384-a001 | 1 | 14 | 14460 |
| W4E4 + SetDecisionHead | trie-384-a002 | 1 | 18 | 20869 |
| W4E4 + SetDecisionHead | trie-384-prune-off | 0 | 0 | 0 |
| W4E4 + SetDecisionHead | trie-512-a001 | 1 | 14 | 15310 |
| W4E4 + SetDecisionHead | trie-512-a002 | 2 | 19 | 22108 |
| W4E4 + SetDecisionHead | trie-512-prune-off | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-192-a001 | 2 | 10 | 11628 |
| orig8m + SetDecisionHead | trie-192-a002 | 2 | 10 | 11628 |
| orig8m + SetDecisionHead | trie-192-prune-off | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-256-a001 | 2 | 12 | 13445 |
| orig8m + SetDecisionHead | trie-256-a002 | 2 | 12 | 13445 |
| orig8m + SetDecisionHead | trie-256-prune-off | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-384-a001 | 2 | 12 | 15830 |
| orig8m + SetDecisionHead | trie-384-a002 | 2 | 12 | 15830 |
| orig8m + SetDecisionHead | trie-384-prune-off | 0 | 0 | 0 |
| orig8m + SetDecisionHead | trie-512-a001 | 4 | 14 | 16589 |
| orig8m + SetDecisionHead | trie-512-a002 | 4 | 14 | 16589 |
| orig8m + SetDecisionHead | trie-512-prune-off | 0 | 0 | 0 |
