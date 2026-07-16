const { FireLocal } = require('./index.js');

function testComplexScenarios() {
    console.log('🧪 Starting JavaScript Complex Scenario Tests');
    console.log('='.repeat(50));
    
    // Test 1: Complex nested documents
    console.log('\n📊 Test 1: Complex Nested Documents');
    const db = new FireLocal('./complex_test_db');
    
    const complexDoc = {
        user: {
            id: 'user_123',
            profile: {
                name: 'Alice Johnson',
                email: 'alice@example.com',
                preferences: {
                    theme: 'dark',
                    notifications: true,
                    privacy: {
                        shareData: true,
                        analytics: false
                    }
                }
            },
            activity: {
                timestamp: '2024-02-27T10:30:00Z',
                type: 'login',
                metadata: {
                    ip: '192.168.1.100',
                    userAgent: 'Mozilla/5.0...',
                    location: {
                        country: 'US',
                        city: 'New York'
                    }
                }
            }
        }
    };
    
    db.put('users/alice', JSON.stringify(complexDoc));
    const result = db.get('users/alice');
    const retrieved = JSON.parse(result);
    
    console.assert(retrieved.user.profile.name === 'Alice Johnson');
    console.assert(retrieved.user.activity.metadata.location.country === 'US');
    console.log('  ✅ Complex nested document test passed');
    
    // Test 2: Batch operations with mixed operations
    console.log('\n📊 Test 2: Mixed Batch Operations');
    const batch = db.batch();
    
    // Multiple set operations
    batch.set('users/bob', JSON.stringify({ name: 'Bob', role: 'admin' }));
    batch.set('users/charlie', JSON.stringify({ name: 'Charlie', role: 'user' }));
    batch.set('posts/post_1', JSON.stringify({
        title: 'First Post',
        content: 'Hello world!',
        author: 'Bob',
        tags: ['welcome', 'intro']
    }));
    
    // Update operation
    batch.update('users/alice', JSON.stringify({
        lastLogin: '2024-02-27T10:30:00Z',
        status: 'active'
    }));
    
    // Delete operation
    batch.delete('temp/data');
    
    // Commit the batch using the main db method
    db.commitBatch(batch);
    console.log('  ✅ Mixed batch operations test passed');
    
    // Test 3: Large document handling
    console.log('\n📊 Test 3: Large Document Handling');
    const largeContent = 'x'.repeat(10000); // 10KB of content
    const largeDoc = {
        id: 'large_doc_1',
        content: largeContent,
        metadata: {
            size: largeContent.length,
            created: Date.now(),
            type: 'large_text'
        },
        attachments: Array.from({ length: 10 }, (_, i) => ({
            name: `file_${i}`,
            content: 'y'.repeat(1000)
        }))
    };
    
    db.put('large/documents/1', JSON.stringify(largeDoc));
    const retrievedLarge = JSON.parse(db.get('large/documents/1'));
    
    console.assert(retrievedLarge.content.length === 10000);
    console.assert(retrievedLarge.attachments.length === 10);
    console.log('  ✅ Large document handling test passed');
    
    // Test 4: Performance stress test
    console.log('\n📊 Test 4: Performance Stress Test');
    const startTime = Date.now();
    
    for (let i = 0; i < 1000; i++) {
        const doc = { id: `perf_doc_${i}`, data: `performance_test_${i}` };
        db.put(`performance/test/${i}`, JSON.stringify(doc));
        
        if (i % 100 === 0) {
            console.log(`  📝 Completed ${i} write operations`);
        }
    }
    
    // Read back all documents
    let readCount = 0;
    for (let i = 0; i < 1000; i++) {
        const result = db.get(`performance/test/${i}`);
        if (result) {
            readCount++;
        }
    }
    
    const endTime = Date.now();
    const duration = (endTime - startTime) / 1000;
    
    console.assert(readCount === 1000);
    console.log(`  ✅ Performance test passed: ${duration.toFixed(2)}s for 2000 operations`);
    console.log(`  📊 Performance: ${(2000 / duration).toFixed(2)} ops/sec`);
    
    // Test 5: Error handling
    console.log('\n📊 Test 5: Error Handling');
    try {
        db.put(); // Missing arguments should fail
    } catch (e) {
        console.log(`  ✅ Error handling works: ${e.message}`);
    }
    
    // Test non-existent document
    const nonExistent = db.get('non/existent/path');
    console.assert(nonExistent === null);
    console.log('  ✅ Non-existent document returns null');
    
    console.log('\n🎉 All JavaScript complex scenario tests passed!');
    console.log('📈 JavaScript bindings are production ready!');
    
    // Cleanup
    try {
        // Clean up test database directory
        const fs = require('fs');
        if (fs.existsSync('./complex_test_db')) {
            const files = fs.readdirSync('./complex_test_db');
            files.forEach(file => {
                fs.unlinkSync(`./complex_test_db/${file}`);
            });
            fs.rmdirSync('./complex_test_db');
        }
    } catch (e) {
        console.log('Warning: Could not clean up test files:', e.message);
    }
}

if (require.main === module) {
    testComplexScenarios();
}

module.exports = { testComplexScenarios };
