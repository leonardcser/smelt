use crate::text::width;
use crate::{render, Error, Paint, Rgb};

const FLOW_TD: &str = r#"graph TD
  Go["Go []; &"] --> Check{"x < 3?"}
  Check -->|"y|n"| Reserve
  Check -- no --> Waitlist
  Reserve --> Paid{Paid?}
  Waitlist --> Notify[Notify buyer]
  Paid -- yes --> Ship
  Paid -- no --> Retry[Retry payment]
  Retry --> Paid
  Ship --> Notify"#;

const FLOW_LR: &str = "flowchart LR
  A[Request] --> B{Valid?}
  B -- yes --> C[Process]
  B -- no --> D[Reject]
  C --> E[(Database)]
  C --> F[Notify user]
  D --> F
  F --> G([End])";

const FLOW_RL: &str = r#"flowchart RL
  A(["请求<br>Ready"]) -->|go| B[[Work next]]
  B --> B
  B -.->|no| C{"Done?<br/>Retry?"}
  C ==> A
  A <--> C"#;

const FLOW_BT: &str = "flowchart BT
  a[Ship 🚀] --> b[/Réponse?/]
  b --> c((请求))
  c --x a
  c --o d>Flag]";

const FLOW_FANOUT: &str = "flowchart TD
  A --> B & C & D
  B --> E
  C --> E
  D --> E
  A --> E
  E --> F
  B --> F
  X[Lonely]
  F -- loop back --> F";

const FLOW_SUBGRAPHS: &str = "flowchart TD
  User((User)) --> UI
  subgraph Frontend
    UI[Web UI] --> Store[State store]
  end
  subgraph Backend[Backend services]
    API[API server] --> DB[(Postgres)]
    API --> Cache[(Redis)]
    subgraph Workers
      Queue --> Job[Job runner]
    end
    API --> Queue
  end
  Store --> API
  Job --> DB
  Backend --> Audit[Audit log]";

const FLOW_SUBGRAPHS_LR: &str = "flowchart LR
  subgraph Client
    CLI[smelt CLI] --> TUI
  end
  subgraph Engine
    Agent --> Tools
    Agent --> LLM[Provider API]
  end
  subgraph Storage
    DB[(SQLite)]
  end
  TUI --> Agent
  Tools --> DB
  Agent --> DB";

#[test]
fn successive_subgraphs_fit_a_terminal_without_splitting_identifiers() {
    let source = "flowchart TB
    subgraph Clients
        T[TUI]
        H[Headless]
        A[ACP]
    end
    subgraph smelt harness
        H --> CH[SessionHandle / SessionEvents]
        A --> CH
        CH --> S[Session command loop]
        S --> RT[SessionRuntime]
        T -->|Synchronous embedding| RT
        RT --> D[Shared turn driver]
        RT --> L[Lua and hooks]
        RT --> P[Persistence]
        D --> E[Engine]
    end
    subgraph Reusable libraries
        E --> K[Kernel]
        K --> M[LLM]
        L --> TO[Tools]
        TO --> W[Workspace]
    end
    W --> LW[LocalWorkspace]
    W --> MW[MemoryWorkspace - tests]
    LW --> OS[Local filesystem and processes]
    SDK[smelt SDK] --> K
    SDK --> M
    SDK --> TO";
    let diagram = render(source, 80).unwrap();
    assert!(diagram.width() <= 80);
    let out = diagram.to_string();
    for label in [
        "SessionHandle",
        "SessionEvents",
        "Synchronous",
        "Reusable libraries",
        "MemoryWorkspace",
    ] {
        assert!(out.contains(label), "{out}");
    }
    assert_eq!(out.matches('▼').count(), source.matches("-->").count());
}

#[test]
fn paths_can_reenter_a_subgraph() {
    let source = "graph TD\nsubgraph Group\nA\nB\nend\nA --> Outside --> B";
    assert_eq!(
        render(source, 80).unwrap().to_string().matches('▼').count(),
        2
    );
}

const SEQUENCE: &str = r#"sequenceDiagram
    autonumber
    actor Buyer
    participant API
    participant Inv as 库存
    participant Pay as Payments
    Buyer->>+API: data[0] = {x: 1}
    API->>Inv: Reserve items
    Inv-->>API: say "hello" | C:\tmp
    opt Items reserved
      loop Up to 3 attempts
        API->>Pay: Charge card
        Pay->>Pay: Check fraud
        Pay--)API: Payment status
      end
      alt Approved
        Note over API,Inv: Payment recorded
        API-->>-Buyer: Order confirmed
      else Declined
        API-xInv: Release items
        Note right of Pay: no retry
        API-->>Buyer: Payment failed
      end
    end"#;

const STATE: &str = r#"stateDiagram-v2
    [*] --> Draft
    state "Order drafted" as Draft
    Draft : Awaiting submission
    Draft --> Validating : submit
    Validating --> Pending : [ready]
    Validating --> Rejected : invalid
    state Pending {
        [*] --> Charging
        Charging --> Charging : retry
        Charging --> [*]
    }
    note right of Pending : not drawn
    Pending --> Packing : paid
    Pending --> Rejected : declined
    Rejected --> Draft : revise
    Packing --> Shipped : dispatch
    Shipped --> [*]"#;

const CLASS: &str = "classDiagram
    class Order {
        +int[] ids
        +String status
        +submit()
        +cancel() bool
    }
    class LineItem {
        +int quantity
        +subtotal() Decimal
    }
    class Payment {
        <<abstract>>
        +Decimal amount
        +authorize()*
    }
    CardPayment : +String lastFour
    Order \"1\" *-- \"1..*\" LineItem : contains
    Order --> Payment : pays with
    Payment <|-- CardPayment
    Repo~T~ ..|> Payment";

const ER: &str = r#"---
title: Shop
---
erDiagram
    CUSTOMER ||--o{ ORDER : places
    CUSTOMER {
        int id PK
        string email UK
    }
    ORDER ||--|{ LINE_ITEM : contains
    LINE_ITEM {
        int order_id PK, FK "order key"
        int quantity
    }
    PRODUCT ||..o{ LINE_ITEM : "appears in""#;

const PIE: &str = "pie showData title Pets adopted
    \"Dogs\" : 386
    \"Cats\" : 85.5
    \"Rats\" : 15";

const GIT: &str = r#"gitGraph
  commit id: "init"
  branch develop
  checkout develop
  commit id: "dev work"
  branch "feature/login" order: 3
  commit id: "login form" tag: "wip"
  checkout main
  commit id: "hotfix" type: HIGHLIGHT
  checkout develop
  merge feature/login
  checkout main
  merge develop tag: "v1.0"
  cherry-pick id: "dev work"
  commit msg: "Revert flag" type: REVERSE"#;

const GANTT: &str = "gantt
  title Release plan
  dateFormat YYYY-MM-DD
  excludes weekends
  section Design
    Research          :done, r1, 2024-01-01, 7d
    Mockups           :active, m1, after r1, 10d
  section Build
    Backend API       :crit, b1, 2024-01-10, 3w
    Frontend          :f1, after m1, 2w
    Integration tests :after b1 f1, 5d
  section Launch
    Beta              :milestone, beta, 2024-02-20, 0d
    Launch prep       :2024-02-19, until beta
    Docs              :2d";

const MINDMAP: &str = "mindmap
  root((Mermaid))
    Origins
      Long history
      ::icon(fa fa-book)
      Popularisation<br>British author
    Research
      On effectiveness
    Tools[Tools]";

const ALL: &[(&str, &str)] = &[
    ("flowchart_td", FLOW_TD),
    ("flowchart_lr", FLOW_LR),
    ("flowchart_rl", FLOW_RL),
    ("flowchart_bt", FLOW_BT),
    ("flowchart_fanout", FLOW_FANOUT),
    ("flowchart_subgraphs", FLOW_SUBGRAPHS),
    ("flowchart_subgraphs_lr", FLOW_SUBGRAPHS_LR),
    ("sequence", SEQUENCE),
    ("state", STATE),
    ("class", CLASS),
    ("er", ER),
    ("pie", PIE),
    ("git", GIT),
    ("gantt", GANTT),
    ("mindmap", MINDMAP),
];

#[test]
fn renders_every_family() {
    for (name, source) in ALL {
        let out = render(source, 120)
            .map(|d| d.to_string())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        insta::assert_snapshot!(*name, out);
    }
}

#[test]
fn output_never_exceeds_width() {
    for (name, source) in ALL {
        for max in [12, 24, 40, 60, 80, 120] {
            match render(source, max).map(|d| d.to_string()) {
                Ok(out) => {
                    let widest = out.lines().map(width).max().unwrap_or(0);
                    assert!(widest <= max, "{name} at {max}: {widest} columns\n{out}");
                }
                Err(Error::TooWide) => {}
                Err(e) => panic!("{name} at {max}: {e}"),
            }
        }
    }
}

#[test]
fn narrow_width_turns_horizontal_flowchart_vertical() {
    let out = render(FLOW_LR, 40).unwrap().to_string();
    insta::assert_snapshot!(out);
}

#[test]
fn every_prefix_renders_or_fails_cleanly() {
    for (_, source) in ALL {
        let mut cut = String::new();
        for c in source.chars() {
            cut.push(c);
            let _ = render(&cut, 80);
        }
    }
}

#[test]
fn rejects_unknown_and_malformed_sources() {
    assert_eq!(
        render("quadrantChart\n  title Plan", 80),
        Err(Error::Unsupported("quadrantChart".into()))
    );
    assert!(matches!(render("", 80), Err(Error::Syntax(_))));
    assert!(matches!(
        render("flowchart TD\n  A --> ", 80),
        Err(Error::Syntax(_))
    ));
    assert!(matches!(
        render("sequenceDiagram\n  loop x\n  A->>B: hi", 80),
        Err(Error::Syntax(_))
    ));
    assert!(matches!(
        render("flowchart XY\n  A --> B", 80),
        Err(Error::Syntax(_))
    ));
}

#[test]
fn labels_too_wide_for_any_layout_fail() {
    assert_eq!(render("mindmap\n  中", 1), Err(Error::TooWide));
    assert_eq!(render("mindmap\n  root", 0), Err(Error::TooWide));
}

#[test]
fn grapheme_clusters_keep_boxes_aligned() {
    let labels = [
        "\u{1100}\u{1161}\u{11a8} jamo",
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} zwj",
        "\u{1f44d}\u{1f3fd} tone",
        "\u{1f1eb}\u{1f1f7} \u{1f1eb}x flags",
        "e\u{301}e\u{301} marks",
    ];
    for label in labels {
        let out = render(&format!("flowchart LR\n  A[{label}] --> B"), 80)
            .unwrap()
            .to_string();
        let rows: Vec<&str> = out.lines().collect();
        assert!(rows[1].contains(label), "{label}:\n{out}");
        assert!(
            rows.iter().all(|row| width(row) == width(rows[0])),
            "{label}:\n{out}"
        );
    }
}

#[test]
fn rejects_oversized_graphs() {
    let mut source = String::from("flowchart TD\n");
    for i in 0..300 {
        source.push_str(&format!("  n{i} --> n{}\n", i + 1));
    }
    assert_eq!(render(&source, 200), Err(Error::TooLarge));
}

#[test]
fn edges_never_share_a_line() {
    // Two edges converge on and diverge from the same nodes; each must keep
    // its own port, so no junction glyph joins different edges.
    let out = render(
        "flowchart TD\n  A --> C\n  B --> C\n  C --> D\n  C --> E",
        80,
    )
    .unwrap()
    .to_string();
    insta::assert_snapshot!(out);
}

#[test]
fn style_statements_paint_nodes_edges_and_labels() {
    let diagram = render(
        "flowchart LR\n  A:::added -->|uses| B\n  class B gone\n  style A color:#fff\n  linkStyle 0 stroke:#00f,color:#f0f\n  classDef added fill:#dfd,stroke:#0a0,font-weight:bold\n  classDef gone stroke:red",
        80,
    )
    .unwrap();
    let spans: Vec<_> = diagram.rows().iter().flatten().collect();
    let painted =
        |text: &str, paint: Paint| spans.iter().any(|s| s.text == text && s.paint == paint);
    let green = Rgb::new(0xdd, 0xff, 0xdd);
    let blue = Some(Rgb::new(0, 0, 255));
    assert!(painted(
        "A",
        Paint {
            fg: Some(Rgb::new(255, 255, 255)),
            bg: Some(green),
            bold: true,
            italic: false
        }
    ));
    assert!(painted(
        "│",
        Paint {
            fg: Some(Rgb::new(0, 0xaa, 0)),
            ..Paint::default()
        }
    ));
    assert!(painted(
        " ",
        Paint {
            bg: Some(green),
            ..Paint::default()
        }
    ));
    assert!(painted(
        "uses",
        Paint {
            fg: Some(Rgb::new(255, 0, 255)),
            ..Paint::default()
        }
    ));
    assert!(spans
        .iter()
        .any(|s| s.text.contains('▶') && s.paint.fg == blue));
    assert!(spans.iter().any(|s| s.text.contains('┌')
        && s.paint
            == Paint {
                fg: Some(Rgb::new(255, 0, 0)),
                ..Paint::default()
            }));
    insta::assert_snapshot!(diagram.to_string());
}
