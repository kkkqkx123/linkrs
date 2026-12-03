# Parity lsqb-sf0.1

| item | value |
|---|---|
| competitor | ladybug 0.22.3 |
| threads | 8 |

| query | competitor exec ms | linkrs exec ms | ratio | rows match |
|---|---|---|---|---|
| lsqb/operators/aggregate_filtered_count | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/aggregate_min_max | 1.551 | 1.230 | 0.793 **>20%** | False |
| lsqb/operators/distinct_limit | 2.507 | 0.765 | 0.305 **>20%** | False |
| lsqb/operators/filter_count_pushed | 1.877 | 1.602 | 0.853 | True |
| lsqb/operators/filter_count_unpushed | 2.229 | 1.598 | 0.717 **>20%** | True |
| lsqb/operators/filter_id_range | 2.077 | 1.785 | 0.859 | False |
| lsqb/operators/filter_or | 1.937 | 1.470 | 0.759 **>20%** | False |
| lsqb/operators/group_by_count | 4.928 | 8.790 | 1.784 **>20%** | False |
| lsqb/operators/join_two_hop | 2.643 | 1.320 | 0.499 **>20%** | False |
| lsqb/operators/order_limit | 1.094 | 1.357 | 1.240 **>20%** | False |
| lsqb/operators/shortest_path | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/undirected_count | 2.443 | 5.142 | 2.105 **>20%** | False |
| lsqb/operators/variable_path_count | 468.728 | 1.500 | 0.003 **>20%** | False |
| lsqb/q1 | 0.451 | 0.105 | 0.233 **>20%** | True |
| lsqb/q2 | 0.413 | 0.555 | 1.342 **>20%** | True |
| lsqb/q3 | 0.449 | 0.463 | 1.032 | True |
| lsqb/q4 | 0.037 | 0.110 | 3.014 **>20%** | True |
| lsqb/q5 | 0.033 | 0.556 | 17.108 **>20%** | True |
| lsqb/q6 | 0.033 | 0.469 | 14.431 **>20%** | True |
| lsqb/q7 | 0.202 | 0.556 | 2.759 **>20%** | True |
| lsqb/q8 | 0.291 | 0.554 | 1.904 **>20%** | True |
| lsqb/q9 | 0.046 | 0.143 | 3.109 **>20%** | True |
