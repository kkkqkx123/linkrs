# Parity lsqb-sf0.1

| item | value |
|---|---|
| competitor | ladybug 0.22.3 |
| threads | 8 |

| query | competitor exec ms | linkrs exec ms | ratio | rows match |
|---|---|---|---|---|
| lsqb/operators/aggregate_filtered_count | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/aggregate_min_max | 1.551 | 1.252 | 0.807 | False |
| lsqb/operators/distinct_limit | 2.507 | 0.797 | 0.318 **>20%** | False |
| lsqb/operators/filter_count_pushed | 1.877 | 1.679 | 0.894 | True |
| lsqb/operators/filter_count_unpushed | 2.229 | 1.679 | 0.753 **>20%** | True |
| lsqb/operators/filter_id_range | 2.077 | 1.688 | 0.813 | False |
| lsqb/operators/filter_or | 1.937 | 1.490 | 0.769 **>20%** | False |
| lsqb/operators/group_by_count | 4.928 | 8.182 | 1.660 **>20%** | False |
| lsqb/operators/join_two_hop | 2.643 | 1.570 | 0.594 **>20%** | False |
| lsqb/operators/order_limit | 1.094 | 1.391 | 1.271 **>20%** | False |
| lsqb/operators/shortest_path | 0.000 | 0.000 | 0.000 | None |
| lsqb/operators/undirected_count | 2.443 | 5.063 | 2.072 **>20%** | False |
| lsqb/operators/variable_path_count | 468.728 | 1.941 | 0.004 **>20%** | False |
| lsqb/q1 | 0.451 | 0.200 | 0.443 **>20%** | True |
| lsqb/q2 | 0.413 | 0.839 | 2.029 **>20%** | True |
| lsqb/q3 | 0.449 | 0.457 | 1.019 | True |
| lsqb/q4 | 0.037 | 0.108 | 2.959 **>20%** | True |
| lsqb/q5 | 0.033 | 0.593 | 18.246 **>20%** | True |
| lsqb/q6 | 0.033 | 0.464 | 14.277 **>20%** | True |
| lsqb/q7 | 0.202 | 0.556 | 2.759 **>20%** | True |
| lsqb/q8 | 0.291 | 0.551 | 1.893 **>20%** | True |
| lsqb/q9 | 0.046 | 0.143 | 3.109 **>20%** | True |
