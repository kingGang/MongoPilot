import { describe, expect, it } from "vitest";
import { analyzeShell } from "@/utils/shell-preflight";

describe("shell execution boundary preview", () => {
  it("resolves aliases, cross-database targets, filters and upsert without executing", () => {
    const result = analyzeShell(
      `const other = db.getSiblingDB("archive"); const coll = other.getCollection("a.b");
      const filter = {tenant: 7}; coll.updateMany(filter, {$set:{active:true}}, {upsert:true});`,
      "shop",
    );
    expect(result.operations).toHaveLength(1);
    expect(result.operations[0]).toMatchObject({
      database: "archive",
      collection: "a.b",
      method: "updateMany",
      write: true,
      filter: { tenant: 7 },
      upsert: true,
      single: false,
    });
  });
  it("flags unbounded empty filters and distinguishes single writes and insertion counts", () => {
    const result = analyzeShell(
      `db.orders.deleteMany({}); db.orders.updateOne({},{$set:{x:1}}); db.orders.insertMany([{x:1},{x:2}]);`,
      "shop",
    );
    expect(result.operations[0].notes.join()).toContain("整个集合");
    expect(result.operations[1].single).toBe(true);
    expect(result.operations[2].insertCount).toBe(2);
  });
  it("expands finite collection-name lists while keeping dynamic loop bounds unknown", () => {
    const result = analyzeShell(
      `const names=["a","b"]; for(const name of names) { db.getCollection(name).createIndex({x:1}); }
      while (shouldContinue()) { db.orders.deleteOne({active:false}); }`,
      "shop",
    );
    expect(result.operations.slice(0, 2).map((o) => o.collection)).toEqual(["a", "b"]);
    expect(result.operations.every((o) => o.conditional)).toBe(true);
    expect(result.complete).toBe(false);
    expect(result.warnings.join()).toContain("循环次数");
  });
  it("does not invent filters or results after reads, branches or prior writes", () => {
    const result = analyzeShell(
      `const row= db.orders.findOne({x:1}); if(row) { db.orders.updateOne({_id:row._id},{$set:{x:2}}); }
      db.orders.insertOne({x:3}); db.orders.deleteMany({x:3});`,
      "shop",
    );
    expect(result.operations.find((o) => o.method === "updateOne")?.filter).toBeUndefined();
    expect(result.warnings.join()).toContain("动态");
    expect(result.operations.at(-1)?.filter).toEqual({ x: 3 });
  });
  it("invalidates mutable filters, object aliases and unknown helper side effects", () => {
    const result = analyzeShell(
      `const f={tenant:1}; const alias=f; alias.tenant=2; db.orders.deleteMany(f);`,
      "shop",
    );
    expect(result.operations[0].filter).toBeUndefined();
    const helper = analyzeShell(`const f={tenant:1}; change(f); db.orders.deleteMany(f);`, "shop");
    expect(helper.complete).toBe(false);
    expect(helper.operations.every((o) => o.filter === undefined)).toBe(true);
  });
  it("never runs editor code, infinite loops or custom constructors", () => {
    (globalThis as any).__preflightRan = false;
    const result = analyzeShell(
      `globalThis.__preflightRan=true; while(true){}; function ObjectId(){globalThis.__preflightRan=true; return 1;}
      db.orders.find({_id:ObjectId("507f1f77bcf86cd799439011")});`,
      "shop",
    );
    expect((globalThis as any).__preflightRan).toBe(false);
    expect(result.operations.at(-1)?.filter).toBeUndefined();
    delete (globalThis as any).__preflightRan;
  });
  it("preserves BSON literals and rejects dynamic dates", () => {
    const result = analyzeShell(
      `db.orders.find({_id:ObjectId("507f1f77bcf86cd799439011"), t:ISODate("2026-01-01T00:00:00Z")}); db.orders.find({t:ISODate()});`,
      "shop",
    );
    expect(result.operations[0].filter?._id).toEqual({ $oid: "507f1f77bcf86cd799439011" });
    expect(result.operations[1].filter).toBeUndefined();
  });
  it("identifies aggregation destinations and unresolved bulk operations", () => {
    const result = analyzeShell(
      `db.orders.aggregate([{$match:{}},{$out:{db:"archive",coll:"snapshot"}}]); db.orders.bulkWrite(ops);`,
      "shop",
    );
    expect(result.operations[0]).toMatchObject({ write: true, destinations: ["archive.snapshot"] });
    expect(result.operations[1].notes.join()).toContain("未知");
    expect(result.complete).toBe(false);
  });
  it("labels syntax errors, load and unknown computed collection names as incomplete", () => {
    expect(analyzeShell("for (", "shop").complete).toBe(false);
    const result = analyzeShell(
      `load("helpers.js"); db.getCollection(dynamicName).updateMany({},{$set:{x:1}});`,
      "shop",
    );
    expect(result.complete).toBe(false);
    expect(result.warnings.join()).toContain("load()");
  });
  it("keeps collation and conditional var rebindings out of numerical estimates", () => {
    const options = analyzeShell(
      `db.orders.updateMany({name:"a"},{$set:{x:1}},{collation:{locale:"en",strength:1}});`,
      "shop",
    );
    expect(options.operations[0].filter).toBeUndefined();
    const chain = analyzeShell(`db.orders.find({name:"a"}).collation({locale:"en"});`, "shop");
    expect(chain.operations[0].filter).toBeUndefined();
    const branch = analyzeShell(
      `var f={tenant:1}; if(flag){var f={};} db.orders.deleteMany(f);`,
      "shop",
    );
    expect(branch.operations[0].filter).toBeUndefined();
  });
  it("does not retain known bindings through a custom constructor", () => {
    const result = analyzeShell(
      `const f={tenant:1}; class Mutator { constructor(){ f.tenant=2; } } new Mutator(); db.orders.deleteMany(f);`,
      "shop",
    );
    expect(result.complete).toBe(false);
    expect(result.operations.every((op) => op.filter === undefined)).toBe(true);
  });
});
