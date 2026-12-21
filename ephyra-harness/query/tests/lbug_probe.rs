//! Probes of lbug semantics the translation relies on. Prints; asserts nothing.
use lbug::{Connection, Database, SystemConfig};

fn q(c: &Connection, s: &str) {
    match c.query(s) {
        Ok(r) => {
            let rows: Vec<String> = r.map(|row| format!("{row:?}")).collect();
            println!("OK  {s}\n    {rows:?}");
        }
        Err(e) => println!("ERR {s}\n    {e}"),
    }
}

#[test]
fn probe() {
    let db = Database::in_memory(SystemConfig::default()).unwrap();
    let c = Connection::new(&db).unwrap();
    for s in [
        "CREATE NODE TABLE Person(name STRING, age INT64, team STRING, PRIMARY KEY(name))",
        "CREATE NODE TABLE Company(name STRING, size INT64, PRIMARY KEY(name))",
        "CREATE REL TABLE Knows(FROM Person TO Person, w INT64)",
        "CREATE REL TABLE WorksAt(FROM Person TO Company)",
        "CREATE (:Person {name: 'a', age: 1, team: 't0'})",
        "CREATE (:Person {name: 'b', age: NULL, team: 't1'})",
        "CREATE (:Person {name: 'c', age: 3})",
        "CREATE (:Person {name: 'B', age: 2, team: 'T'})",
        "MATCH (x:Person {name:'a'}), (y:Person {name:'b'}) CREATE (x)-[:Knows {w: 1}]->(y)",
        "MATCH (x:Person {name:'b'}), (y:Person {name:'c'}) CREATE (x)-[:Knows {w: 1}]->(y)",
        "MATCH (x:Person {name:'a'}), (y:Person {name:'c'}) CREATE (x)-[:Knows {w: 1}]->(y)",
        "MATCH (x:Person {name:'c'}), (y:Person {name:'a'}) CREATE (x)-[:Knows {w: 1}]->(y)",
        "MATCH (x:Person {name:'c'}), (y:Person {name:'c'}) CREATE (x)-[:Knows {w: 1}]->(y)",
    ] {
        q(&c, s);
    }
    // Paths vs endpoint pairs; walk vs trail (cycle c->c, a->c->a).
    q(&c, "MATCH (p:Person {name:'a'})-[:Knows*1..3]->(f:Person) RETURN p.name, f.name ORDER BY f.name");
    q(&c, "MATCH (p:Person {name:'a'})-[:Knows*1..3]-(f:Person) RETURN p.name, f.name ORDER BY f.name");
    q(&c, "MATCH (p:Person {name:'a'})-[:Knows* SHORTEST 1..3]->(f:Person) RETURN p.name, f.name");
    q(&c, "MATCH (p:Person {name:'a'})-[:Knows* TRAIL 1..3]->(f:Person) RETURN p.name, f.name");
    // A single undirected hop over a self-loop and over a 2-cycle.
    q(&c, "MATCH (p:Person)-[:Knows]-(f:Person) RETURN p.name, f.name ORDER BY p.name, f.name");
    // Null ordering default and explicit.
    q(&c, "MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age");
    q(&c, "MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age DESC");
    q(&c, "MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age ASC NULLS FIRST");
    // String ordering: byte order puts 'B' (0x42) and 'T' before 'a'.
    q(&c, "MATCH (p:Person) RETURN p.name ORDER BY p.name");
    q(&c, "MATCH (p:Person) WHERE p.name < 'a' RETURN p.name");
    // Aggregates over no rows, null skipping, types.
    q(&c, "MATCH (p:Person) WHERE p.age > 100 RETURN count(p), sum(p.age), avg(p.age), min(p.name), max(p.age)");
    q(&c, "MATCH (p:Person) RETURN count(p), count(p.age), sum(p.age), avg(p.age), min(p.age)");
    q(&c, "MATCH (p:Person) WHERE p.age > 100 RETURN p.team, count(p)");
    // Three-valued logic and IN.
    q(&c, "MATCH (p:Person) WHERE NOT (p.age > 1) RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.age > 1 OR p.team = 't1' RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.team IN ['t0','t1'] RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE NOT (p.team IN ['t0']) RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE p.age IS NULL RETURN p.name");
    // Negation.
    q(&c, "MATCH (p:Person) WHERE NOT EXISTS { MATCH (p)-[:Knows]->(:Person) } RETURN p.name");
    q(&c, "MATCH (p:Person) WHERE NOT EXISTS { MATCH (p)-[:Knows]->(x:Person) WHERE x.age = 3 } RETURN p.name");
    // Integer overflow on sum.
    q(&c, "UNWIND [9223372036854775807, 1] AS x RETURN sum(x)");
}
