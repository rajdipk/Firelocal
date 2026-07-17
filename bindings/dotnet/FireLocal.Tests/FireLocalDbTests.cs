using System;
using System.Collections.Generic;
using System.IO;
using System.Text.Json;
using Xunit;

namespace FireLocal.Tests
{
    public class FireLocalDbTests : IDisposable
    {
        // Each test instance gets its own directory: FireLocal holds an
        // exclusive process lock on the database directory.
        private readonly string _dbPath =
            Path.Combine(Path.GetTempPath(), "firelocal_dotnet_" + Guid.NewGuid().ToString("N"));

        public void Dispose()
        {
            try { Directory.Delete(_dbPath, true); } catch { /* best effort */ }
        }

        private static long AsLong(object value) =>
            value is JsonElement e ? e.GetInt64() : Convert.ToInt64(value);

        private static string AsString(object value) =>
            value is JsonElement e ? e.GetString()! : (string)value;

        [Fact]
        public void CanCreateInstance()
        {
            using var db = new FireLocalDb(_dbPath);
            Assert.NotNull(db);
        }

        [Fact]
        public void PutAndGetRoundtrip()
        {
            using var db = new FireLocalDb(_dbPath);

            db.Put("users/alice", new Dictionary<string, object>
            {
                ["name"] = "Alice",
                ["age"] = 30
            });

            var result = db.Get("users/alice");
            Assert.NotNull(result);
            Assert.Equal("Alice", AsString(result!["name"]));
            Assert.Equal(30, AsLong(result["age"]));

            Assert.Null(db.Get("users/missing"));
        }

        [Fact]
        public void DeleteRemovesDocument()
        {
            using var db = new FireLocalDb(_dbPath);
            db.Put("users/alice", new Dictionary<string, object> { ["name"] = "Alice" });
            db.Delete("users/alice");
            Assert.Null(db.Get("users/alice"));
        }

        [Fact]
        public void BatchCommitsAtomicallyAndIsReadable()
        {
            using var db = new FireLocalDb(_dbPath);

            var batch = db.Batch();
            batch.Set("users/alice", new Dictionary<string, object> { ["name"] = "Alice" });
            batch.Set("users/bob", new Dictionary<string, object> { ["name"] = "Bob" });
            batch.Delete("users/charlie");
            batch.Commit();

            Assert.NotNull(db.Get("users/alice"));
            Assert.NotNull(db.Get("users/bob"));
            Assert.Null(db.Get("users/charlie"));
        }

        [Fact]
        public void FieldValueTransformsApply()
        {
            using var db = new FireLocalDb(_dbPath);

            db.Put("counters/hits", new Dictionary<string, object> { ["n"] = 5 });
            db.PutWithFieldValues("counters/hits", new Dictionary<string, object>
            {
                ["n"] = FieldValue.Increment(3),
                ["stamp"] = FieldValue.ServerTimestamp()
            });

            var doc = db.Get("counters/hits");
            Assert.NotNull(doc);
            Assert.Equal(8, AsLong(doc!["n"]));
            Assert.True(doc.ContainsKey("stamp"));

            db.PutWithFieldValues("counters/hits", new Dictionary<string, object>
            {
                ["stamp"] = FieldValue.Delete()
            });
            doc = db.Get("counters/hits");
            Assert.False(doc!.ContainsKey("stamp"));
        }

        [Fact]
        public void CompactionReportsRealStats()
        {
            using var db = new FireLocalDb(_dbPath);

            for (int i = 0; i < 10; i++)
            {
                db.Put($"docs/{i}", new Dictionary<string, object> { ["v"] = i });
            }
            db.Flush();
            for (int i = 0; i < 5; i++)
            {
                db.Delete($"docs/{i}");
            }

            var stats = db.Compact();
            Assert.Equal(5, stats.TombstonesRemoved);
            Assert.Equal(5, stats.EntriesAfter);
            Assert.Equal(1, stats.FilesAfter);

            Assert.Null(db.Get("docs/0"));
            Assert.NotNull(db.Get("docs/9"));
        }

        [Fact]
        public void CompactionStatsCalculatesCorrectly()
        {
            var stats = new CompactionStats
            {
                FilesBefore = 5,
                FilesAfter = 1,
                EntriesBefore = 1000,
                EntriesAfter = 750,
                TombstonesRemoved = 250,
                SizeBefore = 1000,
                SizeAfter = 750
            };

            Assert.Equal(250, stats.SizeReduction);
            Assert.Equal(25.0, stats.SizeReductionPercent);
        }
    }
}
