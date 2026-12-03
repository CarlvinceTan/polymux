package main

import (
	"database/sql"
	"fmt"
	"strings"
	"testing"
)

func TestListHandbackRejectsIncompleteBatch(t *testing.T) {
	t.Parallel()
	for _, probe := range []struct {
		name string
		edit string
		want string
	}{
		{"orphan", `DELETE FROM threads WHERE id='agent-00'`, "distinct direct"},
		{"shared journal", `UPDATE sessions SET path='octet:journal-00' WHERE agent_id='agent-01'`, "distinct direct"},
		{"over limit", `INSERT INTO threads VALUES('extra','extra'); INSERT INTO sessions VALUES('extra','octet:extra')`, "at most"},
	} {
		t.Run(probe.name, func(t *testing.T) {
			db, err := sql.Open("sqlite3", ":memory:")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			ctx := t.Context()
			if _, err := db.ExecContext(ctx, `CREATE TABLE sessions(agent_id,path);
				CREATE TABLE threads(id,agent_id);`); err != nil {
				t.Fatal(err)
			}
			for i := handbackLimit - 1; i >= 0; i-- {
				agent := fmt.Sprintf("agent-%02d", i)
				if _, err := db.ExecContext(ctx, `INSERT INTO threads VALUES(?,?)`, agent, agent); err != nil {
					t.Fatal(err)
				}
				if _, err := db.ExecContext(ctx, `INSERT INTO sessions VALUES(?,?)`, agent, fmt.Sprintf("octet:journal-%02d", i)); err != nil {
					t.Fatal(err)
				}
			}
			pointers, err := listHandback(ctx, db)
			if err != nil || len(pointers) != handbackLimit || pointers[0].agent != "agent-00" {
				t.Fatalf("exact-limit batch was not sorted and accepted: %v (%v)", pointers, err)
			}
			if _, err := db.ExecContext(ctx, probe.edit); err != nil {
				t.Fatal(err)
			}
			if pointers, err := listHandback(ctx, db); err == nil || !strings.Contains(err.Error(), probe.want) || len(pointers) != 0 {
				t.Fatalf("invalid batch was not rejected: %v (%v)", pointers, err)
			}
		})
	}
}
