/* A shared extension built for PHP 8.3, which no PHP this build links loads. */
#include "php.h"

#undef ZEND_MODULE_API_NO
#define ZEND_MODULE_API_NO 20230831

zend_module_entry ripht_other_php_probe_module_entry = {
    STANDARD_MODULE_HEADER,
    "ripht_other_php_probe",
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    "1.0",
    STANDARD_MODULE_PROPERTIES
};

ZEND_GET_MODULE(ripht_other_php_probe)
