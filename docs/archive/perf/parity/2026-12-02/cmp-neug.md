# Parity lsqb-sf0.1

| item | value |
|---|---|
| competitor | neug 0.3.1 |
| threads | 8 |

| query | competitor exec ms | linkrs exec ms | ratio | rows match |
|---|---|---|---|---|
| lsqb/operators/aggregate_filtered_count | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/aggregate_min_max | 0.090 | 1.252 | 13.968 **>20%** | False |
| lsqb/operators/distinct_limit | 25.584 | 0.797 | 0.031 **>20%** | False |
| lsqb/operators/filter_count_pushed | 0.135 | 1.679 | 12.450 **>20%** | True |
| lsqb/operators/filter_count_unpushed | 0.279 | 1.679 | 6.017 **>20%** | True |
| lsqb/operators/filter_id_range | 0.132 | 1.688 | 12.761 **>20%** | False |
| lsqb/operators/filter_or | 0.282 | 1.490 | 5.291 **>20%** | False |
| lsqb/operators/group_by_count | 11.603 | 8.182 | 0.705 **>20%** | False |
| lsqb/operators/join_two_hop | 19.760 | 1.570 | 0.079 **>20%** | False |
| lsqb/operators/order_limit | 0.043 | 1.391 | 32.039 **>20%** | False |
| lsqb/operators/shortest_path | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/undirected_count | 1.508 | 5.063 | 3.358 **>20%** | False |
| lsqb/operators/variable_path_count | 95.956 | 1.941 | 0.020 **>20%** | False |
| lsqb/q1 | 0.039 | 0.200 | 5.078 **>20%** | True |
| lsqb/q2 | 3.438 | 0.839 | 0.244 **>20%** | True |
| lsqb/q3 | 2.746 | 0.457 | 0.166 **>20%** | True |
| lsqb/q4 | 0.604 | 0.108 | 0.179 **>20%** | True |
| lsqb/q5 | 7.453 | 0.593 | 0.080 **>20%** | True |
| lsqb/q6 | 6.085 | 0.464 | 0.076 **>20%** | True |
| lsqb/q7 | 4.310 | 0.556 | 0.129 **>20%** | True |
| lsqb/q8 | 5.411 | 0.551 | 0.102 **>20%** | True |
| lsqb/q9 | 5.715 | 0.143 | 0.025 **>20%** | True |
