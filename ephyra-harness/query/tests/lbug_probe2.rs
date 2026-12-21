//! Probes for subqueries, bound edges, alternatives, literal types and transactions.
use lbug::{Connection, Database, SystemConfig};

fn q(c: &Connection, s: &str) {
    match c.query(s) {
        Ok(r) => {
            let rows: Vec<String> = r.map(|row| format!("{:?}", row.map_err(|e| e.to_string()))).collect();
            println!("OK  {s}\n    {rows:?}");
        }
        Err(e) => println!("ERR {s}\n    {e}"),
    }
}

#[test]
fn probe2() {
    let db = Database::in_memory(SystemConfig::default()).unwrap();
    let c = Connection::new(&db).unwrap();
    for s in [
        "CREATE NODE TABLE Person(name STRING, age INT64, born TIMESTAMP, score DOUBLE, tags STRING[], emb FLOAT[3], PRIMARY KEY(name))",
        "CREATE REL TABLE Knows(FROM Person TO Person, w INT64)",
        "CREATE REL TABLE Likes(FROM Person TO Person, w INT64)",
        "CREATE (:Person {name: 'a', age: 1, born: timestamp('2024-01-01 00:00:00.123'), score: 0.5, tags: ['x','y'], emb: [1.0, 0.0, 0.0]})",
        "CREATE (:Person {name: 'b', age: 2, born: NULL, score: NULL, tags: NULL, emb: [0.0, 2.0, 0.0]})",
        "CREATE (:Person {name: 'c', age: NULL, born: timestamp('2023-06-01 12:00:00'), score: -2.0, tags: [], emb: NULL})",
        "MATCH (x:Person {name:'a'}), (y:Person {name:'b'}) CREATE (x)-[:Knows {w: 1}]->(y)",
        "MATCH (x:Person {name:'a'}), (y:Person {name:'b'}) CREATE (x)-[:Knows {w: 2}]->(y)",
        "MATCH (x:Person {name:'a'}), (y:Person {name:'b'}) CREATE (x)-[:Likes {w: 5}]->(y)",
        "MATCH (x:Person {name:'b'}), (y:Person {name:'c'}) CREATE (x)-[:Likes {w: NULL}]->(y)",
        "MATCH (x:Person {name:'c'}), (y:Person {name:'c'}) CREATE (x)-[:Knows {w: 3}]->(y)",
    ] {
        q(&c, s);
    }
    // Correlated EXISTS / COUNT.
    q(&c, "MATCH (p:Person) WHERE EXISTS { MATCH (p)-[:Knows]->(:Person) } RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE COUNT { MATCH (p)-[:Knows]->(:Person) } >= 2 RETURN p.name");
    q(&c, "MATCH (p:Person) RETURN p.name, COUNT { MATCH (p)-[:Knows]->(:Person) } AS n");
    q(&c, "MATCH (p:Person) WHERE COUNT { MATCH (p)-[:Knows]->(x:Person) WHERE x.age > 1 } = 2 RETURN p.name");
    // Bound edges, properties, label().
    q(&c, "MATCH (p:Person)-[e:Knows]->(f:Person) RETURN p.name, f.name, e.w ORDER BY e.w");
    q(&c, "MATCH (p:Person)-[e:Knows|Likes]->(f:Person) RETURN p.name, f.name, label(e), e.w");
    q(&c, "MATCH (p:Person)-[:Knows|Likes]->(f:Person) RETURN p.name, f.name");
    q(&c, "MATCH (p:Person)-[e:Knows|Likes* SHORTEST 1..3]->(f:Person) WHERE p.name <> f.name RETURN p.name, f.name, length(e)");
    q(&c, "MATCH (p:Person)-[e]->(f:Person) RETURN p.name, f.name, label(e)");
    q(&c, "MATCH (p:Person)-[e:Knows]->(f:Person) RETURN sum(e.w), avg(e.w), min(e.w), count(e)");
    // Literals and functions.
    q(&c, "MATCH (p:Person) WHERE p.born >= timestamp('2024-01-01 00:00:00.123') RETURN p.name, p.born");
    q(&c, "MATCH (p:Person) RETURN p.name, p.born ORDER BY p.born");
    q(&c, "MATCH (p:Person) WHERE list_contains(p.tags, 'x') RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.name STARTS WITH 'a' RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.name CONTAINS '' RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.score > 0.25 RETURN p.name, p.score");
    q(&c, "MATCH (p:Person) RETURN p.name, p.age > 1 AS old");
    q(&c, "MATCH (p:Person) WHERE p.emb IS NOT NULL RETURN p.name, array_distance(p.emb, [1.0, 0.0, 0.0]), array_squared_distance(p.emb, [1.0,0.0,0.0])");
    // Cross product with a join filter.
    q(&c, "MATCH (p:Person), (f:Person) WHERE p.age = f.age RETURN p.name, f.name");
    // Relationship uniqueness in one pattern: c->c self-loop used twice?
    q(&c, "MATCH (p:Person)-[:Knows]->(x:Person)-[:Knows]->(y:Person) RETURN p.name, x.name, y.name");
    q(&c, "MATCH (p:Person) WHERE COUNT { MATCH (p)-[:Knows]->(x:Person)-[:Knows]->(y:Person) } >= 1 RETURN p.name");
    q(&c, "MATCH (p:Person)-[e:Knows]-(f:Person) RETURN p.name, f.name, e.w");
    // Aggregate via OPTIONAL MATCH: no match, and all-null values.
    q(&c, "MATCH (p:Person) OPTIONAL MATCH (p)-[e:Likes]->(x:Person) WITH p, sum(e.w) AS s, min(e.w) AS mn, avg(e.w) AS av, count(e.w) AS cn RETURN p.name, s, mn, av, cn");
    q(&c, "MATCH (p:Person) OPTIONAL MATCH (p)-[e:Likes]->(x:Person) WITH p, sum(e.w) AS s WHERE s >= 5 MATCH (p)-[:Knows]->(f:Person) RETURN p.name, f.name");
    q(&c, "MATCH (p:Person)-[:Knows]->(f:Person) WHERE COUNT { MATCH (f)-[:Knows]->(p) } > 0 RETURN p.name, f.name");
    q(&c, "MATCH (p:Person)-[:Knows]->(f:Person) WHERE COUNT { MATCH (p)-[:Knows]->(x:Person) WHERE x.name = f.name } > 0 RETURN p.name, f.name");
    q(&c, "MATCH (p:Person) WHERE COUNT { MATCH (p)-[:Knows]->(x:Person) WHERE NOT EXISTS { MATCH (x)-[:Knows]->(:Person) } } > 0 RETURN p.name");
    // Transactions.
    q(&c, "BEGIN TRANSACTION");
    q(&c, "CREATE (:Person {name: 'z', age: 9})");
    q(&c, "ROLLBACK");
    q(&c, "MATCH (p:Person {name: 'z'}) RETURN p.name");
    q(&c, "CREATE (:Person {name: 'a', age: 1})");
    q(&c, "MATCH (p:Person {name: 'a'}) DETACH DELETE p");
    q(&c, "MATCH ()-[e:Knows]->() RETURN count(e)");
    q(&c, "MERGE (p:Person {name: 'b'}) SET p.age = 7 RETURN p.name, p.age, p.score");
}
