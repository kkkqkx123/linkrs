//! DQL Aggregation Tests
//!
//! Test coverage:
//! - GROUP BY - Grouping results
//! - ORDER BY - Sorting results
//! - LIMIT - Limiting results
//! - SKIP - Skipping results
//! - Aggregate functions: COUNT, SUM, AVG, MIN, MAX
//! - HAVING - Filtering grouped results

use super::common;

use common::test_scenario::TestScenario;
use linkrs_core::value::NullType;
use linkrs_core::Value;
use linkrs_query::parser::Parser;

// ==================== GROUPING SETS / ROLLUP / CUBE Tests ====================

#[test]
fn test_group_by_rollup_parser() {
    // Standalone GROUP BY syntax
    let query = "GROUP BY ROLLUP(category, name) YIELD category, name, count(*) AS cnt";
    let mut parser = Parser::new(query);
    let result = parser.parse();
    assert!(
        result.is_ok(),
        "GROUP BY ROLLUP parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_group_by_cube_parser() {
    let query = "GROUP BY CUBE(category, name) YIELD category, name, count(*) AS cnt";
    let mut parser = Parser::new(query);
    let result = parser.parse();
    assert!(
        result.is_ok(),
        "GROUP BY CUBE parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_group_by_grouping_sets_parser() {
    let query = "GROUP BY GROUPING SETS((category), (name)) YIELD category, name, count(*) AS cnt";
    let mut parser = Parser::new(query);
    let result = parser.parse();
    assert!(
        result.is_ok(),
        "GROUP BY GROUPING SETS parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_group_by_with_rollup_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml(
            "INSERT VERTEX Sale(category, amount) VALUES 1:('Electronics', 100), 2:('Electronics', 200), 3:('Clothing', 150)",
        )
        .assert_success()
        .query("GROUP BY ROLLUP(category) YIELD category, SUM(amount) AS total")
        .assert_error_contains("ROLLUP");
}

#[test]
fn test_group_by_with_cube_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml(
            "INSERT VERTEX Sale(category, amount) VALUES 1:('Electronics', 100), 2:('Electronics', 200), 3:('Clothing', 150)",
        )
        .assert_success()
        .query("GROUP BY CUBE(category) YIELD category, SUM(amount) AS total")
        .assert_error_contains("CUBE");
}

#[test]
fn test_group_by_with_grouping_sets_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml(
            "INSERT VERTEX Sale(category, amount) VALUES 1:('Electronics', 100), 2:('Electronics', 200), 3:('Clothing', 150)",
        )
        .assert_success()
        .query("GROUP BY GROUPING SETS((category)) YIELD category, SUM(amount) AS total")
        .assert_error_contains("GROUPING SETS");
}

// ==================== GROUP BY Parser Tests ====================

#[test]
fn test_group_by_parser_basic() {
    let query = "MATCH (v:Person) RETURN v.age AS age, COUNT(*) AS count GROUP BY v.age";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "GROUP BY parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_group_by_parser_multiple() {
    let query = "MATCH (v:Person) RETURN v.age, v.name, COUNT(*) GROUP BY v.age, v.name";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "GROUP BY multiple fields parsing should succeed: {:?}",
        result.err()
    );
}

// ==================== ORDER BY Parser Tests ====================

#[test]
fn test_order_by_parser_asc() {
    let query = "MATCH (v:Person) RETURN v.name ORDER BY v.age ASC";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "ORDER BY ASC parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_order_by_parser_desc() {
    let query = "MATCH (v:Person) RETURN v.name ORDER BY v.age DESC";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "ORDER BY DESC parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_order_by_parser_multiple() {
    let query = "MATCH (v:Person) RETURN v.name ORDER BY v.age ASC, v.name DESC";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "ORDER BY multiple fields parsing should succeed: {:?}",
        result.err()
    );
}

// ==================== LIMIT/SKIP Parser Tests ====================

#[test]
fn test_limit_parser_basic() {
    let query = "MATCH (v:Person) RETURN v.name LIMIT 10";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "LIMIT parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_skip_parser_basic() {
    let query = "MATCH (v:Person) RETURN v.name SKIP 5 LIMIT 10";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "SKIP parsing should succeed: {:?}",
        result.err()
    );
}

// ==================== Aggregate Function Parser Tests ====================

#[test]
fn test_count_parser() {
    let query = "MATCH (v:Person) RETURN COUNT(v) AS total";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "COUNT parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_sum_parser() {
    let query = "MATCH (v:Person) RETURN SUM(v.age) AS total_age";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "SUM parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_avg_parser() {
    let query = "MATCH (v:Person) RETURN AVG(v.age) AS avg_age";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "AVG parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_min_max_parser() {
    let query = "MATCH (v:Person) RETURN MIN(v.age) AS min_age, MAX(v.age) AS max_age";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "MIN/MAX parsing should succeed: {:?}",
        result.err()
    );
}

// ==================== Aggregation Execution Tests ====================

#[test]
fn test_count_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING)")
        .exec_dml("INSERT VERTEX Person(name) VALUES 1:('A'), 2:('B'), 3:('C')")
        .assert_success()
        .query("MATCH (v:Person) RETURN COUNT(v) AS total")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(3)]);
}

#[test]
fn test_order_by_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING, age INT)")
        .exec_dml("INSERT VERTEX Person(name, age) VALUES 1:('Alice', 30), 2:('Bob', 20), 3:('Charlie', 25)")
        .assert_success()
        .query("MATCH (v:Person) RETURN v.name, v.age ORDER BY v.age ASC")
        .assert_success();
}

#[test]
fn test_limit_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING)")
        .exec_dml("INSERT VERTEX Person(name) VALUES 1:('A'), 2:('B'), 3:('C'), 4:('D'), 5:('E')")
        .assert_success()
        .query("MATCH (v:Person) RETURN v.name LIMIT 3")
        .assert_success()
        .assert_result_count(3);
}

#[test]
fn test_skip_limit_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING)")
        .exec_dml("INSERT VERTEX Person(name) VALUES 1:('A'), 2:('B'), 3:('C'), 4:('D'), 5:('E')")
        .assert_success()
        .query("MATCH (v:Person) RETURN v.name SKIP 2 LIMIT 2")
        .assert_success()
        .assert_result_count(2);
}

// ==================== HAVING Parser Tests ====================

#[test]
fn test_having_parser_basic() {
    let query = "MATCH (v:Person) RETURN v.age, COUNT(*) AS cnt GROUP BY v.age HAVING cnt > 1";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "HAVING parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_having_parser_with_count_star() {
    let query =
        "MATCH (v:Person) RETURN v.city, COUNT(*) AS cnt GROUP BY v.city HAVING COUNT(*) >= 2";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "HAVING with COUNT(*) parsing should succeed: {:?}",
        result.err()
    );
}

#[test]
fn test_having_parser_with_sum() {
    let query = "MATCH (v:Product) RETURN v.category, SUM(v.price) AS total GROUP BY v.category HAVING total > 100";
    let mut parser = Parser::new(query);

    let result = parser.parse();
    assert!(
        result.is_ok(),
        "HAVING with SUM parsing should succeed: {:?}",
        result.err()
    );
}

// ==================== HAVING Execution Tests ====================

#[test]
fn test_having_execution_filter_some() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING, city STRING)")
        .exec_dml("INSERT VERTEX Person(name, city) VALUES 1:('Alice', 'NYC'), 2:('Bob', 'LA'), 3:('Charlie', 'NYC'), 4:('David', 'LA'), 5:('Eve', 'SF')")
        .assert_success()
        .query("MATCH (v:Person) RETURN v.city, COUNT(*) AS cnt GROUP BY v.city HAVING cnt >= 2")
        .assert_success()
        .assert_result_count(2);
}

#[test]
fn test_having_execution_filter_all() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING, city STRING)")
        .exec_dml("INSERT VERTEX Person(name, city) VALUES 1:('Alice', 'NYC'), 2:('Bob', 'LA'), 3:('Charlie', 'SF')")
        .assert_success()
        .query("MATCH (v:Person) RETURN v.city, COUNT(*) AS cnt GROUP BY v.city HAVING cnt >= 2")
        .assert_success()
        .assert_result_empty();
}

#[test]
fn test_having_execution_sum_condition() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml("INSERT VERTEX Sale(category, amount) VALUES 1:('A', 100), 2:('A', 50), 3:('B', 30)")
        .assert_success()
        .query("MATCH (s:Sale) RETURN s.category, SUM(s.amount) AS total GROUP BY s.category HAVING total > 100")
        .assert_success()
        .assert_result_count(1);
}

// ==================== Aggregate Function Execution Tests ====================

#[test]
fn test_sum_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Product(id INT, name STRING, price DOUBLE)")
        .exec_dml("INSERT VERTEX Product(name, price) VALUES 1:('Laptop', 999.99), 2:('Mouse', 29.99), 3:('Keyboard', 79.99)")
        .assert_success()
        .query("MATCH (p:Product) RETURN SUM(p.price) AS total_price")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::Double(999.99 + 29.99 + 79.99)]);
}

#[test]
fn test_avg_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING, age INT)")
        .exec_dml("INSERT VERTEX Person(name, age) VALUES 1:('Alice', 30), 2:('Bob', 25), 3:('Charlie', 35)")
        .assert_success()
        .query("MATCH (p:Person) RETURN AVG(p.age) AS avg_age")
        .assert_success()
        .assert_result_count(1);
}

#[test]
fn test_min_max_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Product(id INT, name STRING, price DOUBLE)")
        .exec_dml("INSERT VERTEX Product(name, price) VALUES 1:('Laptop', 999.99), 2:('Mouse', 29.99), 3:('Keyboard', 79.99)")
        .assert_success()
        .query("MATCH (p:Product) RETURN MIN(p.price) AS min_price, MAX(p.price) AS max_price")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::Double(29.99)])
        .assert_result_contains(vec![Value::Double(999.99)]);
}

#[test]
fn test_sum_int_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Item(id INT, name STRING, quantity INT)")
        .exec_dml("INSERT VERTEX Item(name, quantity) VALUES 1:('A', 10), 2:('B', 20), 3:('C', 30)")
        .assert_success()
        .query("MATCH (i:Item) RETURN SUM(i.quantity) AS total_qty")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(60)]);
}

#[test]
fn test_group_by_with_sum_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml(
            "INSERT VERTEX Sale(category, amount) VALUES 1:('A', 100), 2:('A', 200), 3:('B', 150)",
        )
        .assert_success()
        .query("MATCH (s:Sale) RETURN s.category, SUM(s.amount) AS total GROUP BY s.category")
        .assert_success()
        .assert_result_count(2);
}

#[test]
fn test_group_by_execution() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Product(id INT, name STRING, category STRING, price DOUBLE)")
        .exec_dml("INSERT VERTEX Product(name, category, price) VALUES 1:('Laptop', 'Electronics', 999.99), 2:('Mouse', 'Electronics', 29.99), 3:('Keyboard', 'Electronics', 79.99), 4:('Desk', 'Furniture', 299.99)")
        .assert_success()
        .query("MATCH (p:Product) RETURN p.category, COUNT(*) AS count ORDER BY count DESC")
        .assert_success()
        .assert_result_count(2);
}

// ==================== Aggregate FILTER (WHERE ...) Tests ====================

#[test]
fn test_group_by_aggregate_filter_row_counts() {
    // Unfiltered counts: Electronics 2, Clothing 2.
    // FILTER (WHERE amount > 120): Electronics 1 (200), Clothing 1 (150).
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml("INSERT VERTEX Sale(category, amount) VALUES 1:('Electronics', 100), 2:('Electronics', 200), 3:('Clothing', 150), 4:('Clothing', 50)")
        .assert_success()
        .query("GROUP BY category YIELD category, count(*) AS total")
        .assert_success()
        .assert_result_count(2)
        .assert_result_contains(vec![Value::string("Electronics"), Value::BigInt(2)])
        .query("GROUP BY category YIELD category, count(*) FILTER (WHERE amount > 120) AS total")
        .assert_success()
        .assert_result_count(2)
        .assert_result_contains(vec![Value::string("Electronics"), Value::BigInt(1)])
        .assert_result_contains(vec![Value::string("Clothing"), Value::BigInt(1)]);
}

#[test]
fn test_group_by_having_filters_groups() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Sale(id INT, category STRING, amount INT)")
        .exec_dml("INSERT VERTEX Sale(category, amount) VALUES 1:('Electronics', 100), 2:('Electronics', 200), 3:('Clothing', 150)")
        .assert_success()
        .query("GROUP BY category YIELD category, count(*) AS total")
        .assert_success()
        .assert_result_count(2)
        .query("GROUP BY category YIELD category, count(*) AS total HAVING total > 1")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::string("Electronics"), Value::BigInt(2)]);
}

#[test]
fn test_match_return_aggregate_filter() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("test_space")
        .exec_ddl("CREATE TAG Person(id INT, name STRING, age INT)")
        .exec_dml("INSERT VERTEX Person(name, age) VALUES 1:('Alice', 30), 2:('Bob', 25), 3:('Charlie', 35)")
        .assert_success()
        .query("MATCH (n:Person) RETURN count(n) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(3)])
        .query("MATCH (n:Person) RETURN count(n) FILTER (WHERE n.age > 26) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(2)]);
}

#[test]
fn test_filtered_count_matches_where_count_on_nonempty_input() {
    // The filtered aggregate keeps the original row set and evaluates the
    // predicate per aggregate; the same predicate pushed into WHERE must
    // produce the same count. Both shapes are acceptance anchors for the
    // future vectorized filtered-count path.
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("filtered_count_equivalence")
        .exec_ddl("CREATE TAG Item(id INT, score INT)")
        .exec_dml("INSERT VERTEX Item(score) VALUES 1:(10), 2:(20), 3:(30)")
        .assert_success()
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score > 15) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) WHERE n.score > 15 RETURN count(n) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score > 100) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(0)]);
}

#[test]
fn test_filtered_count_mask_matches_where_count_with_null_keys() {
    // NULL sorts below scalars in expression evaluation. Both the batch
    // mask and the residual filter must keep the NULL row for comparisons
    // that select it, and drop it for comparisons that reject it.
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("filtered_count_nulls")
        .exec_ddl("CREATE TAG Item(id INT, score INT)")
        .exec_dml("INSERT VERTEX Item(score) VALUES 1:(10), 2:(NULL), 3:(30)")
        .assert_success()
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score > 15) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(1)])
        .query("MATCH (n:Item) WHERE n.score > 15 RETURN count(n) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(1)])
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score = 30) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(1)])
        .query("MATCH (n:Item) WHERE n.score = 30 RETURN count(n) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(1)])
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score < 15) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) WHERE n.score < 15 RETURN count(n) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE 15 > n.score) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) WHERE 15 > n.score RETURN count(n) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) RETURN count(n) FILTER (WHERE n.score <= 10) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)])
        .query("MATCH (n:Item) WHERE n.score <= 10 RETURN count(n) AS c")
        .assert_success()
        .assert_result_contains(vec![Value::BigInt(2)]);
}

#[test]
fn test_filtered_count_mixed_aggregates_and_expression_fallback() {
    // An expression outside the typed batch set keeps the generic row path;
    // the unfiltered aggregate beside it must still count every row.
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("filtered_count_mixed")
        .exec_ddl("CREATE TAG Item(id INT, score INT)")
        .exec_dml("INSERT VERTEX Item(score) VALUES 1:(10), 2:(20), 3:(35)")
        .assert_success()
        .query(
            "MATCH (n:Item) RETURN count(n) FILTER (WHERE abs(n.score) > 15) AS c, \
             count(n) AS total",
        )
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(2), Value::BigInt(3)]);
}

#[test]
fn test_typed_group_count_numeric_keys() {
    // The numeric group key takes the typed path; the assertion locks the
    // exact group/count pairs against the generic aggregation path.
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("typed_group_count")
        .exec_ddl("CREATE TAG Item(id INT, bucket INT, score INT)")
        .exec_dml(
            "INSERT VERTEX Item(bucket, score) VALUES 1:(1, 10), 2:(2, 20), 3:(1, NULL), 4:(2, 30), 5:(1, 40)",
        )
        .assert_success()
        .query("GROUP BY bucket YIELD bucket, count(*) AS total")
        .assert_success()
        .assert_result_count(2)
        .assert_result_contains(vec![Value::Int(1), Value::BigInt(3)])
        .assert_result_contains(vec![Value::Int(2), Value::BigInt(2)]);
}

#[test]
fn test_typed_group_count_null_key_keeps_generic_semantics() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("typed_group_null_key")
        .exec_ddl("CREATE TAG Item(id INT, bucket INT)")
        .exec_dml("INSERT VERTEX Item(bucket) VALUES 1:(1), 2:(NULL), 3:(1), 4:(NULL)")
        .assert_success()
        .query("GROUP BY bucket YIELD bucket, count(*) AS total")
        .assert_success()
        .assert_result_count(2)
        .assert_result_contains(vec![Value::Int(1), Value::BigInt(2)])
        .assert_result_contains(vec![Value::Null(NullType::Null), Value::BigInt(2)]);
}

#[test]
fn test_typed_group_count_empty_input_has_no_groups() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("typed_group_empty")
        .exec_ddl("CREATE TAG Item(id INT, bucket INT)")
        .assert_success()
        .query("GROUP BY bucket YIELD bucket, count(*) AS total")
        .assert_success()
        .assert_result_empty();
}

#[test]
fn test_typed_group_count_fallback_shapes() {
    // Multi-key grouping and aggregate FILTER must stay on the generic path.
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("typed_group_fallback")
        .exec_ddl("CREATE TAG Item(id INT, bucket INT, label STRING, score INT)")
        .exec_dml(
            "INSERT VERTEX Item(bucket, label, score) VALUES 1:(1, 'a', 10), 2:(1, 'b', 20), 3:(2, 'a', 30)",
        )
        .assert_success()
        .query("GROUP BY bucket, label YIELD bucket, label, count(*) AS total")
        .assert_success()
        .assert_result_count(3)
        .query("GROUP BY bucket YIELD bucket, count(*) FILTER (WHERE score > 15) AS total")
        .assert_success()
        .assert_result_count(2)
        .assert_result_contains(vec![Value::Int(1), Value::BigInt(1)])
        .assert_result_contains(vec![Value::Int(2), Value::BigInt(1)]);
}

#[test]
fn test_global_count_over_empty_scan_returns_one_zero_row() {
    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("empty_filtered_count")
        .exec_ddl("CREATE TAG EmptyItem(id INT, score INT)")
        .assert_success()
        .query("MATCH (n:EmptyItem) RETURN count(n) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(0)])
        .query("MATCH (n:EmptyItem) RETURN count(n) FILTER (WHERE n.score > 0) AS c")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(0)]);
}

#[test]
fn test_custom_aggregate_match_return() {
    use linkrs_query::executor::expression::functions::{
        global_registry_ref, AggregateFinalCallback, AggregateStepCallback, CFunctionContext,
        CustomFunction,
    };
    use linkrs_core::types::c_api::linkrs_value_t;
    use std::sync::atomic::{AtomicI64, Ordering};

    static TOTAL: AtomicI64 = AtomicI64::new(0);

    extern "C" fn step(
        _context: *mut CFunctionContext,
        argc: i32,
        argv: *mut linkrs_value_t,
    ) {
        assert_eq!(argc, 1);
        let value = unsafe { (*argv).data.integer };
        TOTAL.fetch_add(value, Ordering::SeqCst);
    }

    extern "C" fn finish(context: *mut CFunctionContext) {
        let total = TOTAL.swap(0, Ordering::SeqCst);
        unsafe {
            (*context).set_result(Value::BigInt(total));
        }
    }

    struct Unregister;
    impl Drop for Unregister {
        fn drop(&mut self) {
            global_registry_ref()
                .write()
                .unregister_custom("TEST_MATCH_SUM_AGG");
        }
    }

    let step_callback: AggregateStepCallback = step;
    let finish_callback: AggregateFinalCallback = finish;
    let function = CustomFunction::new_c_aggregate(
        "test_match_sum_agg",
        1,
        false,
        "test aggregate",
        step_callback,
        finish_callback,
        std::ptr::null_mut(),
    );
    global_registry_ref()
        .write()
        .register_custom_full(function);
    let _guard = Unregister;

    TestScenario::new()
        .expect("Failed to create test scenario")
        .setup_space("custom_aggregate")
        .exec_ddl("CREATE TAG Item(id INT, score INT)")
        .exec_dml("INSERT VERTEX Item(score) VALUES 1:(10), 2:(20), 3:(30)")
        .assert_success()
        .query("MATCH (n:Item) RETURN test_match_sum_agg(n.score) AS total")
        .assert_success()
        .assert_result_count(1)
        .assert_result_contains(vec![Value::BigInt(60)]);
}
