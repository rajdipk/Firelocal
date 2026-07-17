using System.Collections.Generic;

namespace FireLocal
{
    /// <summary>
    /// FieldValue helpers for special write operations. These produce the
    /// exact JSON shape the FireLocal core engine understands; use them as
    /// values inside the dictionary passed to
    /// <see cref="FireLocalDb.PutWithFieldValues"/>.
    /// </summary>
    public static class FieldValue
    {
        /// <summary>
        /// Set the field to the server-side timestamp (ms since epoch).
        /// </summary>
        public static Dictionary<string, object> ServerTimestamp()
        {
            return new Dictionary<string, object>
            {
                ["type"] = "ServerTimestamp"
            };
        }

        /// <summary>
        /// Increment a numeric field by <paramref name="n"/> (missing fields
        /// start at 0).
        /// </summary>
        public static Dictionary<string, object> Increment(long n)
        {
            return new Dictionary<string, object>
            {
                ["type"] = "Increment",
                ["value"] = n
            };
        }

        /// <summary>
        /// Add elements to an array field, skipping ones already present.
        /// </summary>
        public static Dictionary<string, object> ArrayUnion(params object[] elements)
        {
            return new Dictionary<string, object>
            {
                ["type"] = "ArrayUnion",
                ["value"] = elements
            };
        }

        /// <summary>
        /// Remove all matching elements from an array field.
        /// </summary>
        public static Dictionary<string, object> ArrayRemove(params object[] elements)
        {
            return new Dictionary<string, object>
            {
                ["type"] = "ArrayRemove",
                ["value"] = elements
            };
        }

        /// <summary>
        /// Delete the field from the document.
        /// </summary>
        public static Dictionary<string, object> Delete()
        {
            return new Dictionary<string, object>
            {
                ["type"] = "Delete"
            };
        }
    }
}
